#[cfg(unix)]
pub(crate) mod bridge;
mod link;
mod peer;
mod provider;
#[cfg(unix)]
pub(crate) mod relay;
pub mod wire;

use std::collections::BTreeSet;
use std::ffi::OsString;
use std::path::PathBuf;
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use serde_json::Value;

pub use link::{AcpError, Control, Link, OpenResult, OpenSource, extra_fields, update_of};
pub use peer::{find_agy, find_agy_in};
pub use provider::AcpProvider;
pub use wisp_protocol::log::{JsonType, UnknownKind, UnknownRecord};

type EnvReader = (&'static str, fn() -> Option<OsString>);

const ENV_READERS: [EnvReader; 19] = [
    ("PATH", || std::env::var_os("PATH")),
    ("HOME", || std::env::var_os("HOME")),
    ("USER", || std::env::var_os("USER")),
    ("LOGNAME", || std::env::var_os("LOGNAME")),
    ("SHELL", || std::env::var_os("SHELL")),
    ("LANG", || std::env::var_os("LANG")),
    ("LC_ALL", || std::env::var_os("LC_ALL")),
    ("LC_CTYPE", || std::env::var_os("LC_CTYPE")),
    ("TERM", || std::env::var_os("TERM")),
    ("TMPDIR", || std::env::var_os("TMPDIR")),
    ("TZ", || std::env::var_os("TZ")),
    ("XDG_RUNTIME_DIR", || std::env::var_os("XDG_RUNTIME_DIR")),
    ("DBUS_SESSION_BUS_ADDRESS", || {
        std::env::var_os("DBUS_SESSION_BUS_ADDRESS")
    }),
    ("HTTPS_PROXY", || std::env::var_os("HTTPS_PROXY")),
    ("https_proxy", || std::env::var_os("https_proxy")),
    ("HTTP_PROXY", || std::env::var_os("HTTP_PROXY")),
    ("http_proxy", || std::env::var_os("http_proxy")),
    ("NO_PROXY", || std::env::var_os("NO_PROXY")),
    ("no_proxy", || std::env::var_os("no_proxy")),
];

pub const REFUSED_METHODS: [&str; 7] = [
    "fs/read_text_file",
    "fs/write_text_file",
    "terminal/create",
    "terminal/output",
    "terminal/wait_for_exit",
    "terminal/kill",
    "terminal/release",
];

pub const START_LIMIT: Duration = Duration::from_secs(30);
pub const CLOSE_LIMIT: Duration = Duration::from_secs(2);
pub const CANCEL_LIMIT: Duration = Duration::from_secs(10);
pub const REACH_LIMIT: Duration = Duration::from_secs(10);

macro_rules! agy_fallback_dir {
    () => {
        ".local/bin"
    };
}

macro_rules! agy_lookup_places {
    () => {
        concat!("on PATH or in ~/", agy_fallback_dir!())
    };
}

#[cfg(unix)]
pub(crate) const AGY_FALLBACK_DIR: &str = agy_fallback_dir!();
pub const AGY_PLACES: &str = agy_lookup_places!();
pub const AUTH_REQUIRED: &str = "Antigravity may not be signed in, or it can't reach Google. Run agy in a terminal to check, then send again.";
pub const AGY_NOT_FOUND: &str = concat!(
    "Wisp couldn't find agy ",
    agy_lookup_places!(),
    ". Install Antigravity, then send again."
);
pub const SLOW_START: &str = "Antigravity didn't start within 30 s.";
pub const CHAT_TURNS_ONLY: &str = "Antigravity answers only chat turns.";
pub const NOT_REACHED: &str = "Antigravity couldn't reach Wisp's tools, so it has only its own.";

pub fn env_allow_list() -> impl Iterator<Item = &'static str> {
    ENV_READERS.iter().map(|&(name, _)| name)
}

#[must_use]
pub fn process_env(name: &str) -> Option<OsString> {
    ENV_READERS
        .iter()
        .find_map(|&(entry, read)| (entry == name).then(read))
        .flatten()
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Launch {
    pub program: Option<PathBuf>,
    pub relay: Option<PathBuf>,
    pub cwd: PathBuf,
    pub mcp_servers: Vec<Value>,
    pub start_limit: Duration,
    pub close_limit: Duration,
    pub cancel_limit: Duration,
    pub reach_limit: Duration,
}

impl Launch {
    #[must_use]
    pub fn agy(cwd: impl Into<PathBuf>) -> Self {
        Self {
            program: None,
            relay: None,
            cwd: cwd.into(),
            mcp_servers: Vec::new(),
            start_limit: START_LIMIT,
            close_limit: CLOSE_LIMIT,
            cancel_limit: CANCEL_LIMIT,
            reach_limit: REACH_LIMIT,
        }
    }
}

#[derive(Debug, Clone)]
pub enum Event {
    Update {
        update: wire::SessionUpdate,
        replay: bool,
        in_prompt: bool,
    },
    Permission {
        id: Value,
        request: Box<wire::PermissionRequest>,
    },
    ConfigOptions {
        options: Vec<wire::ConfigOption>,
        applied: Option<(String, String)>,
    },
    Unknown {
        kind: UnknownKind,
        request: bool,
        replay: bool,
        known_method: Option<&'static str>,
        raw: Value,
    },
    Ended(AcpError),
}

#[must_use]
pub fn unknown_record(
    kind: UnknownKind,
    request: bool,
    replay: bool,
    raw: &Value,
) -> UnknownRecord {
    let (mut count, mut types) = (0, BTreeSet::new());
    let mut add = |value: &Value| {
        count += 1;
        types.insert(match value {
            Value::Null => JsonType::Null,
            Value::Bool(_) => JsonType::Bool,
            Value::Number(_) => JsonType::Number,
            Value::String(_) => JsonType::String,
            Value::Array(_) => JsonType::Array,
            Value::Object(_) => JsonType::Object,
        });
    };
    match raw {
        Value::Null => {}
        Value::Object(map) => map.values().for_each(add),
        Value::Array(items) => items.iter().for_each(add),
        other => add(other),
    }
    UnknownRecord {
        kind,
        request,
        count,
        types: types.into_iter().collect(),
        replay,
        method: None,
    }
}
