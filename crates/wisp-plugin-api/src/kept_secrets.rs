use futures::future::BoxFuture;

use crate::host::CallContext;
use crate::types::ExitStatus;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeepCommand {
    pub program: String,
    pub args: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SeenEnds {
    pub starts_with: String,
    pub ends_with: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeepSource {
    Command(KeepCommand),
    Seen(SeenEnds),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeepRefusal {
    BadName,
    NotText,
    Empty,
    TooLong,
    ManyLines,
    Control,
    NotSeen,
    SeveralSeen,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Kept {
    pub hidden: bool,
    pub already_sent: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ran {
    pub exit: ExitStatus,
    pub errors: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeepEnd {
    Kept(Kept),
    Refused(KeepRefusal),
    Exited(Ran),
    Failed(String),
    Stopped,
    Unavailable,
}

pub trait KeptSecrets: Send + Sync {
    fn keep<'a>(
        &'a self,
        name: String,
        source: KeepSource,
        ctx: &'a dyn CallContext,
    ) -> BoxFuture<'a, KeepEnd>;

    fn names(&self) -> Vec<String>;
}

impl KeptSecrets for () {
    fn keep<'a>(
        &'a self,
        _name: String,
        _source: KeepSource,
        _ctx: &'a dyn CallContext,
    ) -> BoxFuture<'a, KeepEnd> {
        Box::pin(std::future::ready(KeepEnd::Unavailable))
    }

    fn names(&self) -> Vec<String> {
        Vec::new()
    }
}
