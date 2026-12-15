use std::collections::BTreeSet;

use serde::Deserialize;

use crate::models::ModelTable;

pub mod git;

const FULL: &str = "full";

const SHORT: usize = 12;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Spec {
    flow: Option<String>,
    review: Option<ReviewSpec>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReviewSpec {
    #[serde(default)]
    independence: Independence,
    class: Vec<ClassSpec>,
    #[serde(default)]
    rule: Vec<RuleSpec>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
struct ClassSpec {
    name: String,
    reviews: usize,
    #[serde(default)]
    signoff: bool,
    #[serde(default)]
    routes: Vec<RouteSpec>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
struct RouteSpec {
    name: String,
    reviews: usize,
    #[serde(default)]
    signoff: bool,
    chosen_by: Vec<Chooser>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
struct RuleSpec {
    class: String,
    paths: Vec<String>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Independence {
    #[default]
    Family,
    None,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Chooser {
    User,
    Main,
}

impl Chooser {
    fn word(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::Main => "main",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Stage {
    Review,
    Signoff,
}

impl Stage {
    fn word(self) -> &'static str {
        match self {
            Self::Review => "review",
            Self::Signoff => "sign-off",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Record {
    pub base: String,
    pub tree: String,
    pub authors: Vec<String>,
    pub route: String,
    pub chosen_by: Option<Chooser>,
    #[serde(default)]
    pub approval: Vec<Approval>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Approval {
    pub stage: Stage,
    pub model: String,
}

impl Record {
    pub fn parse(text: &str) -> Result<Self, String> {
        toml::from_str(text).map_err(|error| error.message().to_owned())
    }
}

pub fn project_flow(text: &str) -> Result<Option<String>, String> {
    let spec: Spec = toml::from_str(text).map_err(|error| error.message().to_owned())?;
    let Some(flow) = spec.flow else {
        return Ok(None);
    };
    valid_path(&flow)?;
    Ok(Some(flow.trim_end_matches('/').to_owned()))
}

pub fn only_roles(text: &str) -> Result<(), String> {
    let table = toml::from_str::<toml::Table>(text).unwrap_or_default();
    let roles_only = |agents: &toml::Value| {
        agents
            .as_table()
            .is_some_and(|inner| inner.keys().all(|key| key == "presets"))
    };
    if table
        .keys()
        .all(|key| matches!(key.as_str(), "preset" | "agents"))
        && table.get("agents").is_none_or(roles_only)
    {
        return Ok(());
    }
    Err("the flow's settings may hold only preset and [agents.presets]".to_owned())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Table {
    independence: Independence,
    classes: Vec<ClassSpec>,
    rules: Vec<RuleSpec>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Need<'a> {
    independence: Independence,
    class: &'a ClassSpec,
    paths: Vec<(String, bool)>,
}

fn ladder(classes: &[ClassSpec]) -> Result<(), String> {
    if classes.is_empty() {
        return Err("the table has no class".to_owned());
    }
    for (at, class) in classes.iter().enumerate() {
        if class.reviews == 0 {
            return Err(format!("class {} needs at least 1 review", class.name));
        }
        if classes[..at].iter().any(|before| before.name == class.name) {
            return Err(format!("class {} is listed twice", class.name));
        }
        for (place, listed) in class.routes.iter().enumerate() {
            if listed.reviews == 0 {
                return Err(format!(
                    "route {} of class {} needs at least 1 review",
                    listed.name, class.name
                ));
            }
            if listed.name == FULL {
                return Err(format!(
                    "a route of class {} cannot be named {FULL}, the class's own route",
                    class.name
                ));
            }
            if class.routes[..place].iter().any(|r| r.name == listed.name) {
                return Err(format!(
                    "route {} of class {} is listed more than once",
                    listed.name, class.name
                ));
            }
        }
        if let Some(before) = at.checked_sub(1).and_then(|last| classes.get(last))
            && (class.reviews < before.reviews || (before.signoff && !class.signoff))
        {
            return Err(format!(
                "class {} asks for less than {}, which comes before it",
                class.name, before.name
            ));
        }
    }
    Ok(())
}

fn valid_path(path: &str) -> Result<(), String> {
    let body = path.strip_suffix('/').unwrap_or(path);
    let broken = body.contains(['*', '?', '[', '\\'])
        || body.split('/').any(|part| matches!(part, "" | "." | ".."));
    if broken {
        return Err(format!("{path} is not a file or a folder ending in /"));
    }
    Ok(())
}

fn covers(entry: &str, path: &str) -> bool {
    if entry.ends_with('/') {
        path.starts_with(entry)
    } else {
        path == entry
    }
}

fn needs(reviews: usize, signoff: bool) -> String {
    let plural = if reviews == 1 { "" } else { "s" };
    let tail = if signoff { " and a sign-off" } else { "" };
    format!("{reviews} review{plural}{tail}")
}

fn short(id: &str) -> String {
    id.chars().take(SHORT).collect()
}

fn held_by_family(record: &Record, models: &ModelTable) -> Result<(usize, bool), String> {
    let authors: BTreeSet<&str> = record
        .authors
        .iter()
        .map(|author| models.family(author))
        .collect();
    let mut reviewers = BTreeSet::new();
    let mut signed = false;
    for approval in &record.approval {
        let family = models.family(&approval.model);
        if authors.contains(family) {
            return Err(format!(
                "a {} ran on {}, the author's model ({family})",
                approval.stage.word(),
                approval.model
            ));
        }
        match approval.stage {
            Stage::Review => {
                reviewers.insert(family);
            }
            Stage::Signoff => signed = true,
        }
    }
    Ok((reviewers.len(), signed))
}

fn held_by_line(record: &Record) -> (usize, bool) {
    let mut reviews = 0;
    let mut signed = false;
    for approval in &record.approval {
        match approval.stage {
            Stage::Review => reviews += 1,
            Stage::Signoff => signed = true,
        }
    }
    (reviews, signed)
}

fn route(class: &ClassSpec, record: &Record) -> Option<(usize, bool)> {
    if record.route == FULL {
        return Some((class.reviews, class.signoff));
    }
    let listed = class
        .routes
        .iter()
        .find(|listed| listed.name == record.route)?;
    let chosen = record.chosen_by?;
    listed
        .chosen_by
        .contains(&chosen)
        .then_some((listed.reviews, listed.signoff))
}

impl Table {
    pub fn parse(text: &str) -> Result<Self, String> {
        let spec: Spec = toml::from_str(text).map_err(|error| error.to_string())?;
        let Some(review) = spec.review else {
            return Ok(Self::builtin());
        };
        let ReviewSpec {
            independence,
            class,
            rule,
        } = review;
        ladder(&class)?;
        let mut seen = BTreeSet::new();
        for entry in &rule {
            if !class.iter().any(|known| known.name == entry.class) {
                return Err(format!("a rule names the unknown class {}", entry.class));
            }
            for path in &entry.paths {
                valid_path(path)?;
                if !seen.insert(path.clone()) {
                    return Err(format!("{path} is named by more than one rule"));
                }
            }
        }
        Ok(Self {
            independence,
            classes: class,
            rules: rule,
        })
    }

    pub fn builtin() -> Self {
        Self {
            independence: Independence::Family,
            classes: vec![ClassSpec {
                name: "careful".to_owned(),
                reviews: 2,
                signoff: true,
                routes: Vec::new(),
            }],
            rules: Vec::new(),
        }
    }

    pub fn classify(&self, paths: &[String]) -> Need<'_> {
        let strictest = self.classes.len().saturating_sub(1);
        let placed: Vec<(usize, bool, &String)> = paths
            .iter()
            .map(|path| {
                let named = self
                    .rules
                    .iter()
                    .filter(|rule| rule.paths.iter().any(|entry| covers(entry, path)))
                    .filter_map(|rule| {
                        self.classes
                            .iter()
                            .position(|class| class.name == rule.class)
                    })
                    .max();
                (named.unwrap_or(strictest), named.is_some(), path)
            })
            .collect();
        let top = placed.iter().map(|row| row.0).max().unwrap_or(strictest);
        Need {
            independence: self.independence,
            class: &self.classes[top],
            paths: placed
                .into_iter()
                .filter(|(at, ..)| *at == top)
                .map(|(_, named, path)| (path.clone(), named))
                .collect(),
        }
    }
}

impl Need<'_> {
    pub fn has_unnamed(&self) -> bool {
        self.paths.iter().any(|(_, named)| !named)
    }

    pub fn describe(&self) -> String {
        let class = self.class;
        let on = match self.independence {
            Independence::None => needs(class.reviews, false),
            Independence::Family if class.reviews == 1 => {
                "1 review on a model other than the author's".to_owned()
            }
            Independence::Family => format!(
                "{} reviews on different models, neither the author's",
                class.reviews
            ),
        };
        let then = if class.signoff {
            ", then a sign-off"
        } else {
            ""
        };
        let mut lines = vec![format!("{}: {on}{then}", class.name)];
        lines.extend(self.paths.iter().map(|(path, named)| {
            let note = if *named { "" } else { " (no rule names it)" };
            format!("  {path}{note}")
        }));
        if !class.routes.is_empty() {
            let routes: Vec<String> = class
                .routes
                .iter()
                .map(|listed| {
                    let by: Vec<&str> = listed.chosen_by.iter().map(|who| who.word()).collect();
                    format!(
                        "{} ({}; {})",
                        listed.name,
                        needs(listed.reviews, listed.signoff),
                        by.join(" or ")
                    )
                })
                .collect();
            lines.push(format!("  shorter routes: {}", routes.join(", ")));
        }
        lines.join("\n")
    }

    pub fn check(
        &self,
        record: &Record,
        base: &str,
        tree: &str,
        models: &ModelTable,
    ) -> Result<String, String> {
        let class = self.class;
        if record.base != base {
            return Err(format!(
                "the record's base {} is not the reviewed base {}",
                short(&record.base),
                short(base)
            ));
        }
        if record.tree != tree {
            return Err(format!(
                "the record's tree {} is not this tree {}",
                short(&record.tree),
                short(tree)
            ));
        }
        if record.authors.is_empty() {
            return Err("the record names no author model".to_owned());
        }
        let approved = record.approval.iter().map(|approval| &approval.model);
        let mut named = record.authors.iter().chain(approved);
        if self.independence == Independence::Family {
            for model in named {
                if models.find(model).is_none() {
                    return Err(format!(
                        "the record names {model}, which the model file doesn't list"
                    ));
                }
            }
        } else if named.any(|model| model.trim().is_empty()) {
            return Err("the record names a blank model".to_owned());
        }
        let Some((reviews, signoff)) = route(class, record) else {
            return Err(format!(
                "route {} is not allowed for {} when chosen by {}",
                record.route,
                class.name,
                record.chosen_by.map_or("no one", Chooser::word)
            ));
        };
        let (held, signed) = match self.independence {
            Independence::Family => held_by_family(record, models)?,
            Independence::None => held_by_line(record),
        };
        if held < reviews || (signoff && !signed) {
            let first = self
                .paths
                .first()
                .map_or("this change", |(path, _)| path.as_str());
            return Err(format!(
                "{first} needs {} ({}, route {}); this tree has {} on record",
                needs(reviews, signoff),
                class.name,
                record.route,
                needs(held, signed)
            ));
        }
        Ok(format!(
            "{}, route {}: {} on record for tree {}",
            class.name,
            record.route,
            needs(reviews, signoff),
            short(tree)
        ))
    }
}

#[cfg(test)]
mod tests;
