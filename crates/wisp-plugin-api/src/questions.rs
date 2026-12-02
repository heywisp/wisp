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
pub enum OpenBox {
    Secret(SecretOpen),
    Attach(u32),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SecretPosted {
    Open,
    Busy(Option<OpenBox>),
    Unavailable,
    Refused(SecretRefusal),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AttachPosted {
    Open,
    Busy(Option<OpenBox>),
    Unavailable,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Withdrawn {
    Done,
    #[default]
    NothingOpen,
    UserTyping,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenPrompt {
    pub prompt: Prompt,
    pub call_id: String,
    pub process: Option<u32>,
    pub title: String,
}

pub trait Questions: Send + Sync {
    fn post<'a>(&'a self, items: Vec<Question>, ctx: &'a dyn CallContext) -> BoxFuture<'a, Posted>;

    fn post_secret<'a>(
        &'a self,
        ask: SecretAsk,
        ctx: &'a dyn CallContext,
    ) -> BoxFuture<'a, SecretPosted>;

    fn post_attach<'a>(
        &'a self,
        process: u32,
        reason: String,
        ctx: &'a dyn CallContext,
    ) -> BoxFuture<'a, AttachPosted>;

    fn withdraw<'a>(
        &'a self,
        prompt: Prompt,
        process: Option<u32>,
        ctx: &'a dyn CallContext,
    ) -> BoxFuture<'a, Withdrawn>;

    fn open(&self) -> Vec<OpenPrompt>;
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

    fn post_attach<'a>(
        &'a self,
        _process: u32,
        _reason: String,
        _ctx: &'a dyn CallContext,
    ) -> BoxFuture<'a, AttachPosted> {
        Box::pin(std::future::ready(AttachPosted::Unavailable))
    }

    fn withdraw<'a>(
        &'a self,
        _prompt: Prompt,
        _process: Option<u32>,
        _ctx: &'a dyn CallContext,
    ) -> BoxFuture<'a, Withdrawn> {
        Box::pin(std::future::ready(Withdrawn::NothingOpen))
    }

    fn open(&self) -> Vec<OpenPrompt> {
        Vec::new()
    }
}
