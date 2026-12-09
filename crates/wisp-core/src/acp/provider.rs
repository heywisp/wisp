use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use futures::StreamExt;
use futures::future::BoxFuture;
use futures::stream::BoxStream;
use wisp_protocol::{Billing, ErrorKind};

use super::{CHAT_TURNS_ONLY, Launch};
use crate::endpoints::{EndpointError, ProviderKind, ResolvedEndpoint};
use crate::models::list::{self, LISTED_ONLY, ListCell, ModelList, SavedList};
use crate::provider::{ModelCapabilities, Provider, ProviderError, ProviderEvent, Request};

#[derive(Clone)]
pub struct AcpProvider {
    list_key: Option<String>,
    list: ListCell,
}

impl fmt::Debug for AcpProvider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AcpProvider").finish_non_exhaustive()
    }
}

impl AcpProvider {
    pub fn from_endpoint(endpoint: &ResolvedEndpoint) -> Result<Self, EndpointError> {
        Ok(Self {
            list_key: list::key(
                &endpoint.base_url,
                &endpoint.credential,
                endpoint.name.as_str(),
            ),
            list: ListCell::default(),
        })
    }

    #[must_use]
    pub fn with_saved_list(mut self, folder: Option<&Path>) -> Self {
        let (list, meta) = SavedList::take_with_meta(folder, self.list_key.as_deref());
        self.list = ListCell::new_with_meta(list, meta);
        self
    }
}

impl Provider for AcpProvider {
    fn stream(&self, _: &Request<'_>) -> BoxStream<'static, Result<ProviderEvent, ProviderError>> {
        futures::stream::once(futures::future::ready(Err(ProviderError::new(
            ErrorKind::InvalidRequest,
            CHAT_TURNS_ONLY,
        ))))
        .boxed()
    }

    fn cache_prefix(&self, _: &Request<'_>) -> Option<String> {
        None
    }

    fn kind(&self) -> ProviderKind {
        ProviderKind::Antigravity
    }

    fn billing(&self) -> Billing {
        self.kind().official_auth().billing()
    }

    fn default_model(&self) -> String {
        self.list.default_model().unwrap_or_default()
    }

    fn capabilities(&self, model: &str) -> Option<ModelCapabilities> {
        self.list
            .get()?
            .capabilities(self.kind(), model, None, LISTED_ONLY)
    }

    fn list_key(&self) -> Option<&str> {
        self.list_key.as_deref()
    }

    fn model_list(&self) -> Option<Arc<ModelList>> {
        self.list.get()
    }

    fn complete_model_list(&self) -> Option<Arc<ModelList>> {
        self.list.get()
    }

    fn refresh_list(&self, folder: PathBuf, _always: bool) -> BoxFuture<'static, ()> {
        let cell = self.list.clone();
        let key = self.list_key.clone();
        Box::pin(async move {
            if let (Some(list), meta) = SavedList::take_with_meta(Some(&folder), key.as_deref()) {
                cell.replace(list, meta);
            }
        })
    }

    fn external(&self) -> Option<Launch> {
        Some(Launch::agy("."))
    }
}
