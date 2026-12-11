use std::ops::Range;
use std::path::Path;
use std::time::Duration;

use hyper_util::client::proxy::matcher::Matcher;
use reqwest::{ClientBuilder, Url};
use serde::{Deserialize, Serialize};
use toml::de::DeValue;
use wisp_protocol::settings::ClientVersion;

use crate::endpoints::{ProviderKind, ResolvedEndpoint};
use crate::models::list::{ListWait, REFRESH_AFTER};
use crate::models::{ModelTable, RowError, bad_value, table_of};
use crate::plan_usage::record::{self, Claim};

const LOOKUP_TIMEOUT: Duration = Duration::from_secs(3);
const RELEASE_LIMIT: usize = 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Latest {
    pub url: Url,
    pub tag_prefix: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Client {
    pub version: ClientVersion,
    pub latest: Option<Latest>,
    pub pinned: Option<ClientVersion>,
}

impl Client {
    pub(crate) fn parse(at: &Range<usize>, value: &DeValue<'_>) -> Result<Self, RowError> {
        let bad = || {
            bad_value(
                "client",
                "a table with a version of three dot-separated numbers, an optional clean HTTPS latest URL and a tag_prefix of at most 16 ASCII letters, digits, hyphens or underscores",
                at,
            )
        };
        let [Some(version), latest, tag_prefix] =
            table_of(["version", "latest", "tag_prefix"], value, &bad)?
        else {
            return Err(bad());
        };
        let version = version
            .as_str()
            .and_then(ClientVersion::parse)
            .ok_or_else(bad)?;
        let tag_prefix = match tag_prefix {
            Some(value) => value
                .as_str()
                .filter(|prefix| {
                    prefix.len() <= 16
                        && prefix
                            .bytes()
                            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
                })
                .ok_or_else(bad)?,
            None => "",
        };
        let latest = latest
            .map(|value| -> Result<_, RowError> {
                let url = value
                    .as_str()
                    .and_then(|s| Url::parse(s).ok())
                    .filter(|url| {
                        url.scheme() == "https"
                            && url.has_host()
                            && url.username().is_empty()
                            && url.password().is_none()
                            && url.query().is_none()
                            && url.fragment().is_none()
                    })
                    .ok_or_else(bad)?;
                Ok(Latest {
                    url,
                    tag_prefix: tag_prefix.to_owned(),
                })
            })
            .transpose()?;
        Ok(Self {
            version,
            latest,
            pinned: None,
        })
    }
}

pub(super) fn for_account(
    row: &Client,
    subscription: bool,
    official: bool,
    pinned: Option<ClientVersion>,
) -> Option<Client> {
    subscription.then(|| Client {
        version: row.version,
        latest: row.latest.as_ref().filter(|_| official).cloned(),
        pinned,
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lookup {
    NoRelease,
    Busy,
    Unrecorded(Option<ClientVersion>),
    Kept(ClientVersion, Option<Failure>),
    Found(ClientVersion),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Failure {
    ProxyCredentials,
    ProxyScheme,
    Timeout,
    Connect,
    Http(u16),
    Invalid,
    Unknown,
}

impl Failure {
    pub fn detail(self) -> String {
        let cause = match self {
            Self::ProxyCredentials => "the selected proxy URL contains credentials",
            Self::ProxyScheme => "the selected proxy is not HTTP or HTTPS",
            Self::Timeout => "the request timed out",
            Self::Connect => "couldn't connect to GitHub",
            Self::Http(status) => return format!(" (HTTP {status})"),
            Self::Invalid => "the release response was invalid",
            Self::Unknown => return String::new(),
        };
        format!(" ({cause})")
    }
}

pub(super) fn account_client(endpoint: &ResolvedEndpoint) -> Option<Client> {
    ModelTable::shared()
        .provider(endpoint.provider)
        .and_then(|row| row.client.as_ref())
        .and_then(|row| {
            for_account(
                row,
                endpoint.credential.subscription().is_some(),
                endpoint.official(),
                endpoint.client_version,
            )
        })
}

pub async fn check_account(endpoint: &ResolvedEndpoint, folder: Option<&Path>) -> Lookup {
    let Some(client) = account_client(endpoint) else {
        return Lookup::NoRelease;
    };
    check(&client, folder, endpoint.provider).await
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Record {
    pub(super) version: Option<ClientVersion>,
    pub(super) checked: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) found_at: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) failure: Option<Failure>,
}

#[derive(Debug)]
pub struct Status {
    pub version: ClientVersion,
    pub recorded: Option<ClientVersion>,
    pub found_at: Option<jiff::Timestamp>,
    pub failure: Option<Failure>,
}

pub fn account_status(endpoint: &ResolvedEndpoint, folder: Option<&Path>) -> Option<Status> {
    let client = account_client(endpoint)?;
    let saved = saved(folder, endpoint.provider)?;
    Some(Status {
        version: selected(&client, || saved.version),
        recorded: saved.version,
        found_at: saved
            .found_at
            .and_then(|at| jiff::Timestamp::from_second(at).ok()),
        failure: saved.failure,
    })
}

pub(super) fn record_alias(kind: ProviderKind) -> String {
    format!("client-{}", kind.as_str())
}

pub(super) fn current(client: &Client, folder: Option<&Path>, kind: ProviderKind) -> ClientVersion {
    selected(client, || {
        saved(folder, kind).and_then(|saved| saved.version)
    })
}

fn saved(folder: Option<&Path>, kind: ProviderKind) -> Option<Record> {
    record::read(folder?, &record_alias(kind))
}

fn selected(client: &Client, found: impl FnOnce() -> Option<ClientVersion>) -> ClientVersion {
    client.pinned.or_else(found).unwrap_or(client.version)
}

pub(super) async fn resolve(
    client: &Client,
    folder: Option<&Path>,
    kind: ProviderKind,
) -> ClientVersion {
    if let Some(version) = client.pinned {
        return version;
    }
    match attempt(client, folder, kind, false).await {
        Lookup::Found(version) | Lookup::Kept(version, _) | Lookup::Unrecorded(Some(version)) => {
            version
        }
        _ => current(client, folder, kind),
    }
}

async fn check(client: &Client, folder: Option<&Path>, kind: ProviderKind) -> Lookup {
    attempt(client, folder, kind, true).await
}

async fn attempt(
    client: &Client,
    folder: Option<&Path>,
    kind: ProviderKind,
    force: bool,
) -> Lookup {
    let Some(latest) = &client.latest else {
        return Lookup::NoRelease;
    };
    let Some(folder) = folder else {
        return Lookup::Unrecorded(None);
    };
    let alias = record_alias(kind);
    let _lock = match record::claim(folder, &alias) {
        Claim::Held(lock) => lock,
        Claim::Busy => return Lookup::Busy,
        Claim::Unshared => return Lookup::Unrecorded(None),
    };
    let now = jiff::Timestamp::now().as_second();
    let Ok(saved) = record::try_read::<Record>(folder, &alias) else {
        return Lookup::Unrecorded(None);
    };
    let fallback = saved
        .and_then(|saved| saved.version)
        .unwrap_or(client.version);
    if !force && saved.is_some_and(|saved| now.saturating_sub(saved.checked) < REFRESH_AFTER) {
        return Lookup::Kept(fallback, None);
    }
    let mut attempt = Record {
        checked: now,
        ..saved.unwrap_or_default()
    };
    if record::write(folder, &alias, &attempt).is_err() {
        return Lookup::Unrecorded(None);
    }
    ListWait::reserve_for_release(LOOKUP_TIMEOUT);
    let found = match lookup(latest).await {
        Ok(found) => found,
        Err(failure) => {
            attempt.failure = Some(failure);
            let _ = record::write(folder, &alias, &attempt);
            return Lookup::Kept(fallback, Some(failure));
        }
    };
    attempt.version = Some(found);
    attempt.found_at = Some(jiff::Timestamp::now().as_second());
    attempt.failure = None;
    match record::write(folder, &alias, &attempt) {
        Ok(()) => Lookup::Found(found),
        Err(_) => Lookup::Unrecorded(Some(found)),
    }
}

fn release_client(url: &Url) -> Result<ClientBuilder, Failure> {
    let mut builder = reqwest::Client::builder().no_proxy();
    #[cfg(test)]
    if url.scheme() == "http" && url.host_str() == Some("127.0.0.1") {
        return Ok(builder);
    }
    let target = url.as_str().parse().map_err(|_| Failure::Unknown)?;
    if let Some(proxy) = Matcher::from_system().intercept(&target) {
        let uri = proxy.uri();
        if proxy.basic_auth().is_some()
            || proxy.raw_auth().is_some()
            || uri.authority().is_some_and(|a| a.as_str().contains('@'))
        {
            return Err(Failure::ProxyCredentials);
        }
        if !matches!(uri.scheme_str(), Some("http" | "https")) {
            return Err(Failure::ProxyScheme);
        }
        builder =
            builder.proxy(reqwest::Proxy::all(uri.to_string()).map_err(|_| Failure::Unknown)?);
    }
    Ok(builder)
}

pub(crate) async fn lookup(latest: &Latest) -> Result<ClientVersion, Failure> {
    let client = release_client(&latest.url)?
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .timeout(LOOKUP_TIMEOUT)
        .build()
        .map_err(|_| Failure::Unknown)?;
    let response = client
        .get(latest.url.clone())
        .header(reqwest::header::ACCEPT, "application/vnd.github+json")
        .header("x-github-api-version", "2022-11-28")
        .header(reqwest::header::USER_AGENT, crate::plugin::http::USER_AGENT)
        .send()
        .await
        .map_err(|error| {
            if error.is_timeout() {
                Failure::Timeout
            } else if error.is_connect() {
                Failure::Connect
            } else {
                Failure::Unknown
            }
        })?;
    if response.status() != reqwest::StatusCode::OK {
        return Err(Failure::Http(response.status().as_u16()));
    }
    let bytes = super::body::read_capped(response, RELEASE_LIMIT)
        .await
        .map_err(|error| match error {
            super::body::Unread::TimedOut => Failure::Timeout,
            _ => Failure::Invalid,
        })?;
    if bytes.trim_ascii_start().first() != Some(&b'{') {
        return Err(Failure::Invalid);
    }
    let release = serde_json::from_slice(&bytes).map_err(|_| Failure::Invalid)?;
    tag_version(&release, &latest.tag_prefix).ok_or(Failure::Invalid)
}

#[derive(Deserialize)]
struct Release {
    tag_name: String,
    draft: bool,
    prerelease: bool,
}

fn tag_version(release: &Release, prefix: &str) -> Option<ClientVersion> {
    if release.draft || release.prerelease || release.tag_name.len() > 64 {
        return None;
    }
    ClientVersion::parse(release.tag_name.strip_prefix(prefix)?)
}

#[cfg(test)]
mod tests;
