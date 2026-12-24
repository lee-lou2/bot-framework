//! Per-person feature access kept in the database: levels, the overlay onto a profile snapshot, and the store ports.
//!
//! A profile opts in with `features`. Rows add a person or replace a person's roles, and a level replaces one
//! feature's scopes; every ceiling that already applies stays. Super admins and non-people are left to the profile.

use crate::{
    id::{PrincipalId, ProfileId},
    port::Reply,
    profile::{Scopes, Snapshot},
    scope,
};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

pub mod directory;
pub mod plan;
mod resolve;

pub const MAX_FEATURES: usize = 32;
pub const MAX_TITLE_CHARS: usize = 40;
/// A profile keeps the latest knocks of this many people, for this many days.
pub const MAX_KNOCKS: usize = 100;
pub const KNOCK_DAYS: i64 = 30;

#[derive(Clone, Copy, Debug, Default, Eq, Ord, PartialEq, PartialOrd)]
pub enum Level {
    #[default]
    None,
    Read,
    Write,
}

impl Level {
    pub fn as_str(self) -> &'static str {
        match self {
            Level::None => "none",
            Level::Read => "read",
            Level::Write => "write",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "none" => Some(Level::None),
            "read" => Some(Level::Read),
            "write" => Some(Level::Write),
            _ => None,
        }
    }
}

/// One `profile.yaml` `features` entry. `write` includes `read`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Feature {
    pub title: String,
    pub read: Scopes,
    pub write: Scopes,
}

impl Feature {
    /// Every scope the feature covers.
    pub fn scopes(&self) -> impl Iterator<Item = &String> {
        self.read.iter().chain(&self.write)
    }

    pub fn granted(&self, level: Level) -> Scopes {
        match level {
            Level::None => Scopes::new(),
            Level::Read => self.read.clone(),
            Level::Write => self.scopes().cloned().collect(),
        }
    }

    /// `read` means something only with read scopes and `write` only with write scopes.
    pub fn offers(&self, level: Level) -> bool {
        match level {
            Level::None => true,
            Level::Read => !self.read.is_empty(),
            Level::Write => !self.write.is_empty(),
        }
    }

    /// What `scopes` amount to: `write`, `read`, `none`, or `partial` when they hold only some of a level.
    pub fn standing(&self, scopes: &Scopes) -> &'static str {
        if !self.write.is_empty() && self.scopes().all(|s| scopes.contains(s)) {
            "write"
        } else if !self.read.is_empty() && self.read.is_subset(scopes) {
            "read"
        } else if self.scopes().any(|s| scopes.contains(s)) {
            "partial"
        } else {
            "none"
        }
    }
}

/// Replaces the scopes of every feature named in `levels` with what its level holds.
pub fn apply_levels(
    scopes: &mut Scopes,
    features: &BTreeMap<String, Feature>,
    levels: &BTreeMap<String, Level>,
) {
    for (id, level) in levels {
        if let Some(feature) = features.get(id) {
            scopes.retain(|s| !feature.read.contains(s) && !feature.write.contains(s));
            scopes.extend(feature.granted(*level));
        }
    }
}

/// A person the database adds, or whose roles it replaces.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Person {
    pub name: Option<String>,
    /// `None` keeps the roles `profile.yaml` gives; empty blocks the person.
    pub roles: Option<BTreeSet<String>>,
}

/// The access rows of one profile.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Rows {
    /// Bumped by every change, so a change worked out from older rows is refused.
    pub version: u64,
    pub people: BTreeMap<PrincipalId, Person>,
    pub levels: BTreeMap<PrincipalId, BTreeMap<String, Level>>,
}

impl Rows {
    /// What `edit` leaves behind, exactly as the store writes it.
    pub fn apply(&mut self, principal: &PrincipalId, edit: &Edit) {
        match edit {
            Edit::Set { person, levels } => {
                if let Some(person) = person {
                    self.people.insert(principal.clone(), person.clone());
                }
                if !levels.is_empty() {
                    let kept = self.levels.entry(principal.clone()).or_default();
                    kept.extend(levels.iter().map(|(f, l)| (f.clone(), *l)));
                }
            }
            Edit::Block { name } => {
                let kept = self.people.get(principal).and_then(|p| p.name.clone());
                let blocked = Person {
                    name: name.clone().or(kept),
                    roles: Some(BTreeSet::new()),
                };
                self.people.insert(principal.clone(), blocked);
                self.levels.remove(principal);
            }
            Edit::Remove => {
                self.people.remove(principal);
                self.levels.remove(principal);
            }
        }
    }
}

/// Whether the database may manage `principal`: a person who is not a super admin of the profile.
pub fn manageable(snapshot: &Snapshot, principal: &PrincipalId) -> bool {
    principal.is_human() && !snapshot.is_super_admin(principal)
}

/// `snapshot` with `rows` applied, or `None` when they change nothing.
///
/// Unknown roles and features are ignored; a row left without a single declared role blocks the person.
pub fn overlay(snapshot: &Snapshot, rows: &Rows) -> Option<Snapshot> {
    if snapshot.features.is_empty() {
        return None;
    }
    let mut members = snapshot.members.clone();
    for (principal, person) in &rows.people {
        let Some(roles) = &person.roles else { continue };
        if !manageable(snapshot, principal) {
            continue;
        }
        let known: BTreeSet<String> = roles
            .iter()
            .filter(|role| snapshot.roles.contains_key(*role))
            .cloned()
            .collect();
        if known.is_empty() {
            members.remove(principal);
        } else {
            members.insert(principal.clone(), known);
        }
    }
    let levels: BTreeMap<_, _> = rows
        .levels
        .iter()
        .filter(|(principal, _)| {
            manageable(snapshot, principal) && members.contains_key(*principal)
        })
        .filter_map(|(principal, chosen)| {
            let known: BTreeMap<String, Level> = chosen
                .iter()
                .filter(|(feature, _)| snapshot.features.contains_key(*feature))
                .map(|(feature, level)| (feature.clone(), *level))
                .collect();
            (!known.is_empty()).then(|| (principal.clone(), known))
        })
        .collect();
    if members == snapshot.members && levels == snapshot.levels {
        return None;
    }
    Some(Snapshot {
        members,
        levels,
        ..snapshot.clone()
    })
}

/// A person's scopes under the profile ceiling; empty when they are not a member.
pub fn held_scopes(snapshot: &Snapshot, principal: &PrincipalId) -> Scopes {
    scope::role_scopes(snapshot, principal)
        .unwrap_or_default()
        .into_iter()
        .filter(|s| snapshot.policy.scopes.contains(s))
        .collect()
}

/// The one line the model reads about the requester, such as `Browser=read, Website=write`; `None` without features.
pub fn summary(snapshot: &Snapshot, principal: &PrincipalId) -> Option<String> {
    if snapshot.features.is_empty() {
        return None;
    }
    let held = held_scopes(snapshot, principal);
    let parts: Vec<String> = snapshot
        .features
        .values()
        .map(|f| format!("{}={}", f.title, f.standing(&held)))
        .collect();
    Some(parts.join(", "))
}

/// Someone the gateway turned away for not being a member; the name is theirs to choose and unverified.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Knock {
    pub principal: PrincipalId,
    pub name: Option<String>,
    pub last_seen_ms: i64,
    pub count: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Action {
    Grant,
    Revoke,
}

impl Action {
    /// Audit action word.
    pub fn code(self) -> &'static str {
        match self {
            Action::Grant => "access.grant",
            Action::Revoke => "access.revoke",
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Edit {
    /// Writes the person row, when given, and these feature levels.
    Set {
        person: Option<Person>,
        levels: BTreeMap<String, Level>,
    },
    /// Writes an empty role list and drops the person's levels.
    Block { name: Option<String> },
    /// Deletes every row of the person.
    Remove,
}

/// One change to a person's access, stored with its history and audit row in one transaction.
#[derive(Clone, Debug)]
pub struct Change {
    pub profile: ProfileId,
    /// `Rows::version` it was worked out from.
    pub expected: u64,
    /// Who made it: a principal, or `cli:uid:<uid>` for the command line.
    pub actor: String,
    pub principal: PrincipalId,
    pub action: Action,
    pub edit: Edit,
}

pub trait AccessStore: Send + Sync {
    /// The version of every profile that has ever had a change.
    fn access_versions(&self) -> Reply<'_, BTreeMap<ProfileId, u64>>;
    fn access_rows<'a>(&'a self, profile: &'a ProfileId) -> Reply<'a, Rows>;
    /// Applies a change; `Conflict` when the rows moved past `Change::expected`.
    fn change_access(&self, change: Change) -> Reply<'_, ()>;
    /// Notes a non-member who addressed the bot, keeping the latest `MAX_KNOCKS` for `KNOCK_DAYS`.
    fn record_knock(
        &self,
        profile: ProfileId,
        principal: PrincipalId,
        name: Option<String>,
    ) -> Reply<'_, ()>;
    /// Newest first.
    fn recent_knocks<'a>(&'a self, profile: &'a ProfileId) -> Reply<'a, Vec<Knock>>;
}

/// What the access tools work from: the profile as written, its rows, and recent knocks.
#[derive(Clone)]
pub struct Book {
    pub declared: Arc<Snapshot>,
    pub rows: Rows,
    pub knocks: Vec<Knock>,
}

impl Book {
    /// The name on record for a person: the database row's, else the one `profile.yaml` gives.
    pub(crate) fn recorded_name(&self, principal: &PrincipalId) -> Option<&String> {
        self.rows
            .people
            .get(principal)
            .and_then(|p| p.name.as_ref())
            .or_else(|| self.declared.member_names.get(principal))
    }
}

pub trait AccessBook: Send + Sync {
    fn read<'a>(&'a self, profile: &'a ProfileId) -> Reply<'a, Book>;
    /// Writes one change and makes it visible to this process before returning.
    fn write(&self, change: Change) -> Reply<'_, ()>;
}

#[cfg(test)]
mod tests;
