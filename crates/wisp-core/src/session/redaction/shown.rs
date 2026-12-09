use wisp_protocol::agents::AgentEntry;
use wisp_protocol::opening::{
    AccountFacts, ModelFacts, Said, SearchForms, SearchPair, StartNote, StartPick, Who,
};
use wisp_protocol::plan_usage::{PlanUsage, UsageState};
use wisp_protocol::plugin::{CommandBusy, Setting};
use wisp_protocol::settings::{
    AppliedChange, EffortVariant, FileState, SettingsSnapshot, scrubbed_with,
};
use wisp_protocol::subscription_auth::{
    AuthEvent, AuthOutcome, Followed, PresetGone, PrivateChallenge, Stayed, SubscriptionEndpoint,
    Unusable, Way, WayOrigin,
};
use wisp_protocol::{
    ChatRow, Continued, HistoryChange, NextTurn, Now, Opening, SpendDay, SpendWindow, StartSaid,
    Warmth,
};

use super::{Content, Mask, Model, Scrub, drop_held, held_window};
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
    Self { warnings, note, continued } => [note, continued] {
        warnings.redact(&redactions.long_text());
    },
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
    Self::Is(who, text) | Self::Lacks(who, text) | Self::State(who, text) => [who] {
        text.redact(&redactions.long_text());
    },
    Self::StartsOn(who, model, intended) => [who, model, intended] models [model],
    Self::Text(text) => [] { text.redact(&redactions.long_text()); },
});

content!(SearchForms, redactions, {
    Self { requested: _, chat_only: _, pairs, refused, kept, always_on } => [pairs, refused, always_on] {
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

content!(ChatRow, redactions, {
    Self { id: _, name, topic: _, typed: _, active_at: _, account, mark: _, model, agents: _,
        open_elsewhere: _, hosted: _ } => [name, account, model] models [model],
});

content!(AgentEntry, redactions, {
    Self { path: _, name: _, session_id: _, parent: _, preset: _, model, effort: _, cache_ttl: _, depth: _,
        state: _, activity: _, spent_usd: _, plan_usd: _, billing: _, lower_bound: _, accounts, checklist: _,
        last_report: _, cwd: _, running_ms: _, since_ms: _, context: _, keep_warm: _, endpoint, provider: _,
        priced: _, preset_change: _,
    } => [model, endpoint] models [model] { drop_held(accounts, redactions.held); },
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

content!(Way, redactions, {
    Self { chat, follow: _, stay: _, charges: _, origins } => [chat, origins],
});

content!(WayOrigin, redactions, {
    Self { account, provider: _, billing: _, model, effort: _ } => [account, model] models [model],
});

content!(Followed, redactions, {
    Self { agent: _, model, effort: _, rebuild_usd: _, from, to } => [model, from, to] models [model],
});

content!(Stayed, redactions, {
    Self { agent: _, charges: _, busy: _, account, from } => [account, from],
});

content!(PresetGone, redactions, {
    Self { preset, account, runs: _ } => [preset, account],
});

content!(Unusable, redactions, {
    Self { account, state, sign_in: _ } => [account, state],
});

content!(PrivateChallenge, redactions, {
    Self { login: _, provider: _, alias, kind: _, authorization_url: _, expires_in_secs: _, opened: _ }
        => [alias],
});

content!(SubscriptionEndpoint, redactions, {
    Self { alias, provider: _, storage: _, is_default: _, state: _ } => [alias],
});

content!(AuthOutcome, redactions, {
    Self::Challenge { challenge } => [challenge],
    Self::Ready { endpoint, previous_cleanup_pending: _ }
    | Self::SavedNotReady { endpoint, previous_cleanup_pending: _ } => [endpoint],
    Self::Status { endpoints } => [endpoints],
    Self::LoggedOut {
        alias, remote_revoked: _, cleanup_pending: _, also, left_sign_ins, left_keys, new_start,
        moved, stay, stopped, presets,
    } => [alias, also, left_sign_ins, left_keys, new_start, moved, stay, stopped, presets],
    Self::LogoutNeeds { fixed: _, deletes_keys_of, new_start, ways, presets }
        => [deletes_keys_of, new_start, ways, presets],
    Self::Cancelled { login: _ } => [],
    Self::Failed { kind: _, message, problem: _, same_account } => [message, same_account],
});

content!(AuthEvent, redactions, {
    Self { request: _, outcome } => [outcome],
});

content!(UsageState, redactions, {
    Self { snapshot, loading: _, stale: _, error: _ } => [snapshot],
});

content!(PlanUsage, redactions, {
    Self { plan_tier: _, availability: _, windows } => [] {
        windows.retain(|window| !held_window(window, redactions.held, RedactionKind::Held));
    },
});

content!(SpendDay, redactions, {
    Self { day: _, accounts, total: _ } => [] { drop_held(accounts, redactions.held); },
});

content!(SpendWindow, redactions, {
    Self { since: _, accounts, total: _ } => [] { drop_held(accounts, redactions.held); },
});
