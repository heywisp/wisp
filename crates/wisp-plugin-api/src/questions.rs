use futures::future::BoxFuture;

use crate::host::{CallContext, SecretAsk, SecretRefusal};
use crate::types::Question;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Posted {
    Open,
    Busy,
    Unavailable,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Prompt {
    Questions,
    Secret,
    Attach,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SecretOpen {
    pub name: String,
    pub process: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SecretPosted {
    Open,
    Busy(Option<SecretOpen>),
    Unavailable,
    Refused(SecretRefusal),
}

pub trait Questions: Send + Sync {
    fn post<'a>(&'a self, items: Vec<Question>, ctx: &'a dyn CallContext) -> BoxFuture<'a, Posted>;

    fn post_secret<'a>(
        &'a self,
        ask: SecretAsk,
        ctx: &'a dyn CallContext,
    ) -> BoxFuture<'a, SecretPosted>;

    fn withdraw<'a>(&'a self, prompt: Prompt, ctx: &'a dyn CallContext) -> BoxFuture<'a, bool>;
}

impl Questions for () {
    fn post<'a>(
        &'a self,
        _items: Vec<Question>,
        _ctx: &'a dyn CallContext,
    ) -> BoxFuture<'a, Posted> {
        Box::pin(std::future::ready(Posted::Unavailable))
    }

    fn post_secret<'a>(
        &'a self,
        _ask: SecretAsk,
        _ctx: &'a dyn CallContext,
    ) -> BoxFuture<'a, SecretPosted> {
        Box::pin(std::future::ready(SecretPosted::Unavailable))
    }

    fn withdraw<'a>(&'a self, _prompt: Prompt, _ctx: &'a dyn CallContext) -> BoxFuture<'a, bool> {
        Box::pin(std::future::ready(false))
    }
}
