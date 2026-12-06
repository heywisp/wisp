use std::collections::BTreeMap;
use std::sync::Arc;

use serde::{Deserialize, Deserializer, Serialize, de};

use crate::settings::EndpointSummary;
use crate::{AgentEvent, CacheTtl, Effort, InputId};

pub const EARLIER_NOT_NEXT: &str = "that isn't the next part of the earlier history";

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct SessionView {
    pub events: Vec<AgentEvent>,
    pub returned: Vec<Returned>,
    pub input_ids: Vec<String>,
    pub started: Option<Pair>,
    #[serde(deserialize_with = "retry_pairs")]
    pub retried_on: BTreeMap<u64, Pair>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub earlier: Option<u64>,
    #[serde(default, skip_serializing_if = "crate::is_false")]
    pub pages: bool,
}

impl SessionView {
    pub fn page_cursor(&self) -> Option<u64> {
        self.earlier.filter(|_| self.pages)
    }
}

fn retry_pairs<'de, D: Deserializer<'de>>(input: D) -> Result<BTreeMap<u64, Pair>, D::Error> {
    BTreeMap::<String, Pair>::deserialize(input)?
        .into_iter()
        .map(|(turn, pair)| {
            turn.parse()
                .map(|turn| (turn, pair))
                .map_err(de::Error::custom)
        })
        .collect()
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Pair {
    pub endpoint: String,
    pub model: String,
    pub effort: Effort,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Returned {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<InputId>,
    pub text: String,
    pub images: Vec<ReturnedImage>,
    pub missing: usize,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReturnedImage {
    pub data: Arc<str>,
    pub width: u32,
    pub height: u32,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Now {
    pub endpoint: String,
    pub model: String,
    pub effort: Effort,
    pub cache_ttl: CacheTtl,
    pub next: Option<NextTurn>,
    pub endpoints: Vec<EndpointSummary>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct NextTurn {
    pub endpoint: Option<String>,
    pub model: Option<String>,
    pub effort: Option<Effort>,
    pub cache_ttl: Option<CacheTtl>,
}
