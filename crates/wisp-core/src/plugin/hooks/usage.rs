use std::sync::{Arc, atomic::Ordering};

use tokio::task::JoinHandle;
use wisp_plugin_api::hooks::Event;
use wisp_plugin_api::usage::AccountUsage;

use super::Engine;
use super::engine::Payload;
use super::points::USAGE_CHANGED;
use crate::plan_usage::PlanUsageCache;
use crate::plugin::KernelHost;

pub struct UsageLane(JoinHandle<()>);

fn comparable(mut rows: Vec<AccountUsage>) -> Vec<AccountUsage> {
    for row in &mut rows {
        for window in &mut row.windows {
            window.observed_at = 0;
        }
    }
    rows
}

fn changed_rows(previous: &mut Vec<AccountUsage>, rows: Vec<AccountUsage>) -> bool {
    let rows = comparable(rows);
    if *previous == rows {
        return false;
    }
    *previous = rows;
    true
}

impl UsageLane {
    pub fn start(engine: Arc<Engine>, host: Arc<KernelHost>, cache: &PlanUsageCache) -> Self {
        let mut changes = cache.changes();
        let mut previous = comparable(host.usage_accounts());
        Self(tokio::spawn(async move {
            loop {
                let (usage_changed, spend_changed) = tokio::select! {
                    changed = changes.changed() => {
                        if changed.is_err() {
                            break;
                        }
                        (true, false)
                    }
                    () = host.usage_asked.notified() => {
                        let spend = host.spend_asked.swap(false, Ordering::AcqRel);
                        let reader = host.clone();
                        let spend_changed = tokio::task::spawn_blocking(move || {
                            #[cfg(test)]
                            let _guard = reader.usage_gate.blocking_lock();
                            let snapshot = reader.snapshot();
                            let now = snapshot.clock.now();
                            for account in snapshot.usage_accounts.iter().filter_map(|account| account.usage.as_ref()) {
                                let _ = snapshot.usage_cache.state(&account.name, now.as_second());
                            }
                            spend && reader.read_spend(&snapshot, now)
                        })
                        .await
                        .unwrap_or_default();
                        #[cfg(test)]
                        host.usage_done.add_permits(1);
                        let usage_changed = changes.has_changed().unwrap_or_default();
                        if usage_changed {
                            changes.borrow_and_update();
                        }
                        (usage_changed, spend_changed)
                    }
                };
                let rows_changed =
                    usage_changed && changed_rows(&mut previous, host.usage_accounts());
                if !rows_changed && !spend_changed {
                    continue;
                }
                engine.mark(USAGE_CHANGED);
                if engine.attached(USAGE_CHANGED) {
                    engine
                        .clone()
                        .fire_detached(
                            USAGE_CHANGED,
                            Payload::Hook(Event::Custom(wisp_plugin_api::hooks::Custom {
                                point: USAGE_CHANGED.to_owned(),
                                version: "1".to_owned(),
                                payload: String::new(),
                            })),
                        )
                        .await;
                    engine.mark(USAGE_CHANGED);
                }
            }
        }))
    }
}

impl Drop for UsageLane {
    fn drop(&mut self) {
        self.0.abort();
    }
}

#[cfg(test)]
mod tests;
