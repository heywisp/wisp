use futures::StreamExt;
use futures::stream::BoxStream;
use wisp_protocol::{Billing, ErrorKind};

use super::{Launch, OWN_CHAT};
use crate::endpoints::{EndpointError, ProviderKind, ResolvedEndpoint};
use crate::provider::{Provider, ProviderError, ProviderEvent, Request};

#[derive(Debug, Clone)]
pub struct AcpProvider(());

impl AcpProvider {
    pub fn from_endpoint(_endpoint: &ResolvedEndpoint) -> Result<Self, EndpointError> {
        Ok(Self(()))
    }
}

impl Provider for AcpProvider {
    fn stream(&self, _: &Request<'_>) -> BoxStream<'static, Result<ProviderEvent, ProviderError>> {
        futures::stream::once(futures::future::ready(Err(ProviderError::new(
            ErrorKind::InvalidRequest,
            OWN_CHAT,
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

    fn external(&self) -> Option<Launch> {
        Some(Launch::agy("."))
    }
}
