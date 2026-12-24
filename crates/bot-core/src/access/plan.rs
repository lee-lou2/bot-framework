//! What a grant or a revoke would do: resolving the person, checking the request, and the change it makes.
//!
//! Pure, so the tools and the command line decide the same way, and an approval card can be worked out again.

use super::{
    Action, Book, Edit, Level, Person, apply_levels, held_scopes, overlay, resolve::resolve,
};
use crate::{id::PrincipalId, identity::display_name, profile::Snapshot};
use std::collections::{BTreeMap, BTreeSet};

pub const CARD_PERSON: &str = "Person";
pub const CARD_NAME: &str = "Name";
pub const CARD_NAME_NOTE: &str = "Name note";
pub const CARD_CHANGE: &str = "Change";
pub const CARD_ROLE: &str = "Role";
pub const CARD_ACCESS: &str = "Access: ";
/// Features whose standing changes without being asked for: a role does it, or rows left from before.
pub const CARD_ALSO: &str = "Also: ";
/// Features a level from before still holds beyond what the new role gives.
pub const CARD_KEPT: &str = "Kept: ";
const UNVERIFIED: &str = "chosen by them, not verified";

/// What someone asks for, as the tools and the command line take it.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Ask {
    /// A principal, or a name exactly as stored or as it last knocked.
    pub person: String,
    pub name: Option<String>,
    pub role: Option<String>,
    pub features: BTreeMap<String, Level>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Source {
    Profile,
    Added,
    Knock,
}

impl Source {
    pub fn as_str(self) -> &'static str {
        match self {
            Source::Profile => "profile",
            Source::Added => "added",
            Source::Knock => "knock",
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Candidate {
    pub principal: PrincipalId,
    pub name: Option<String>,
    pub source: Source,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Refusal {
    Disabled,
    UnknownPerson(Vec<Candidate>),
    Ambiguous(Vec<Candidate>),
    /// The name is one someone chose for themselves, and a member with no name on record could be meant.
    NameUnverified(Vec<Candidate>),
    SuperAdmin,
    NotAPerson,
    UnknownFeature(Vec<String>),
    UnavailableLevel(String),
    UnknownRole(Vec<String>),
    RoleNeeded(Vec<String>),
    NotAMember,
    Raises(Vec<String>),
    Unchanged,
}

impl Refusal {
    /// Fixed audit word.
    pub fn code(&self) -> &'static str {
        match self {
            Refusal::Disabled => "access_disabled",
            Refusal::UnknownPerson(_) => "person_unknown",
            Refusal::Ambiguous(_) => "person_ambiguous",
            Refusal::NameUnverified(_) => "person_unverified",
            Refusal::SuperAdmin => "super_admin",
            Refusal::NotAPerson => "not_a_person",
            Refusal::UnknownFeature(_) => "feature_unknown",
            Refusal::UnavailableLevel(_) => "level_unavailable",
            Refusal::UnknownRole(_) => "role_unknown",
            Refusal::RoleNeeded(_) => "role_needed",
            Refusal::NotAMember => "not_member",
            Refusal::Raises(_) => "would_raise",
            Refusal::Unchanged => "unchanged",
        }
    }

    pub fn message(&self) -> String {
        match self {
            Refusal::Disabled => "this profile does not manage access by feature".to_owned(),
            Refusal::UnknownPerson(_) => {
                "no one is known by that name; use one of these principals".to_owned()
            }
            Refusal::Ambiguous(_) => {
                "more than one person has that name; use one of these principals".to_owned()
            }
            Refusal::NameUnverified(_) => {
                "that name is not verified and some members have no name on record; use one of these principals"
                    .to_owned()
            }
            Refusal::SuperAdmin => {
                "super admins are set in profile.yaml and cannot be changed here".to_owned()
            }
            Refusal::NotAPerson => {
                "only people can be changed, not service or API principals".to_owned()
            }
            Refusal::UnknownFeature(known) => {
                format!("unknown feature; use one of {}", list(known))
            }
            Refusal::UnavailableLevel(feature) => format!("{feature} has no such level"),
            Refusal::UnknownRole(known) => format!("unknown role; use one of {}", list(known)),
            Refusal::RoleNeeded(known) => {
                format!("a new person needs a role; use one of {}", list(known))
            }
            Refusal::NotAMember => "that person has no access to take away".to_owned(),
            Refusal::Raises(features) => format!(
                "this would raise {}; use access.grant for that",
                list(features)
            ),
            Refusal::Unchanged => "they already have exactly that access".to_owned(),
        }
    }

    pub fn candidates(&self) -> Option<&[Candidate]> {
        match self {
            Refusal::UnknownPerson(found)
            | Refusal::Ambiguous(found)
            | Refusal::NameUnverified(found) => Some(found),
            _ => None,
        }
    }
}

fn list(words: &[String]) -> String {
    words.join(", ")
}

/// A change ready to write, and what an approval card shows for it.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Plan {
    pub principal: PrincipalId,
    pub name: Option<String>,
    /// Plain labels and values; `Ask::from_card` reads them back, so a card can be worked out again.
    pub card: BTreeMap<String, String>,
    pub edit: Edit,
}

impl Plan {
    /// The card without the lines that name a base role: a model would quote the ID back to people.
    pub fn without_roles(&self) -> BTreeMap<String, String> {
        let mut shown = self.card.clone();
        shown.retain(|label, value| {
            label != CARD_ROLE && !(label == CARD_CHANGE && value.starts_with("role: "))
        });
        shown
    }
}

impl Ask {
    /// The request a card from `grant` or `revoke` stands for, or `None` when it is not such a card.
    pub fn from_card(declared: &Snapshot, card: &BTreeMap<String, String>) -> Option<Ask> {
        let mut ask = Ask {
            person: card.get(CARD_PERSON)?.clone(),
            name: card.get(CARD_NAME).cloned(),
            role: card.get(CARD_ROLE).cloned(),
            features: BTreeMap::new(),
        };
        for (label, value) in card {
            let Some(title) = label.strip_prefix(CARD_ACCESS) else {
                continue;
            };
            let id = declared.features.iter().find(|(_, f)| f.title == title)?.0;
            let level = Level::parse(value.rsplit_once('→')?.1.trim())?;
            ask.features.insert(id.clone(), level);
        }
        Some(ask)
    }
}

/// Feature IDs exist and offer the level; `allow_none` is for revoking.
fn check_features(
    declared: &Snapshot,
    features: &BTreeMap<String, Level>,
    allow_none: bool,
) -> Result<(), Refusal> {
    if declared.features.is_empty() {
        return Err(Refusal::Disabled);
    }
    for (id, level) in features {
        let Some(feature) = declared.features.get(id) else {
            let known = declared.features.keys().cloned().collect();
            return Err(Refusal::UnknownFeature(known));
        };
        if !feature.offers(*level) || (*level == Level::None && !allow_none) {
            return Err(Refusal::UnavailableLevel(feature.title.clone()));
        }
    }
    Ok(())
}

fn guard(declared: &Snapshot, principal: &PrincipalId) -> Result<(), Refusal> {
    if declared.is_super_admin(principal) {
        return Err(Refusal::SuperAdmin);
    }
    if !principal.is_human() {
        return Err(Refusal::NotAPerson);
    }
    Ok(())
}

/// Roles a new person may be given by default or are offered: the profile's roles minus those super admins hold.
fn assignable(declared: &Snapshot) -> Vec<String> {
    let held: BTreeSet<&String> = declared
        .super_admins
        .iter()
        .filter_map(|p| declared.members.get(p))
        .flatten()
        .collect();
    declared
        .roles
        .keys()
        .filter(|r| !held.contains(r))
        .cloned()
        .collect()
}

fn knock_name<'a>(book: &'a Book, principal: &PrincipalId) -> Option<&'a String> {
    book.knocks
        .iter()
        .find(|k| k.principal == *principal)
        .and_then(|k| k.name.as_ref())
}

/// Card values both actions start with.
fn header(book: &Book, principal: &PrincipalId, name: Option<&String>) -> BTreeMap<String, String> {
    let mut card = BTreeMap::from([(CARD_PERSON.to_owned(), principal.0.clone())]);
    if let Some(name) = name {
        card.insert(CARD_NAME.to_owned(), name.clone());
        if book.recorded_name(principal).is_none() && knock_name(book, principal) == Some(name) {
            card.insert(CARD_NAME_NOTE.to_owned(), UNVERIFIED.to_owned());
        }
    }
    card
}

/// Every feature asked for, plus every other one whose standing `edit` changes.
fn access_lines(
    card: &mut BTreeMap<String, String>,
    book: &Book,
    current: &Snapshot,
    principal: &PrincipalId,
    edit: &Edit,
    asked: &BTreeMap<String, Level>,
) {
    let declared = &*book.declared;
    let mut rows = book.rows.clone();
    rows.apply(principal, edit);
    let after = overlay(declared, &rows).unwrap_or_else(|| declared.clone());
    let (held, then) = (
        held_scopes(current, principal),
        held_scopes(&after, principal),
    );
    // A level left in place outlives a role change, so a card that changes the role says what it keeps.
    let reroled = current
        .members
        .get(principal)
        .zip(after.members.get(principal))
        .is_some_and(|(old, new)| old != new);
    let mut role_only = after.clone();
    role_only.levels.remove(principal);
    let by_role = held_scopes(&role_only, principal);
    for (id, feature) in &declared.features {
        let before = feature.standing(&held);
        let kept = reroled
            && feature
                .scopes()
                .any(|s| then.contains(s) && !by_role.contains(s));
        match asked.get(id) {
            Some(level) => card.insert(
                format!("{CARD_ACCESS}{}", feature.title),
                format!("{before} → {}", level.as_str()),
            ),
            None if before != feature.standing(&then) => card.insert(
                format!("{CARD_ALSO}{}", feature.title),
                format!("{before} → {}", feature.standing(&then)),
            ),
            None if kept => card.insert(
                format!("{CARD_KEPT}{}", feature.title),
                feature.standing(&then).to_owned(),
            ),
            None => None,
        };
    }
}

/// What granting `ask` does: roles for a new or unblocked person and a level for every feature named.
pub fn grant(book: &Book, ask: &Ask) -> Result<Plan, Refusal> {
    let declared = &*book.declared;
    check_features(declared, &ask.features, false)?;
    let principal = resolve(book, &ask.person, Action::Grant)?;
    guard(declared, &principal)?;
    let current = overlay(declared, &book.rows).unwrap_or_else(|| declared.clone());
    let row = book.rows.people.get(&principal);
    let member = current.members.get(&principal);
    let listed = declared.members.contains_key(&principal);
    let blocked = member.is_none() && (listed || row.is_some());

    let role = match &ask.role {
        Some(role) if !declared.roles.contains_key(role) => {
            let known = declared.roles.keys().cloned().collect();
            return Err(Refusal::UnknownRole(known));
        }
        Some(role) if member.is_some_and(|m| m.len() == 1 && m.contains(role)) => None,
        Some(role) => Some(role.clone()),
        // A blocked profile member goes back to the roles profile.yaml gives.
        None if member.is_some() || listed => None,
        None => match assignable(declared).as_slice() {
            [only] => Some(only.clone()),
            [] => {
                return Err(Refusal::RoleNeeded(
                    declared.roles.keys().cloned().collect(),
                ));
            }
            several => return Err(Refusal::RoleNeeded(several.to_vec())),
        },
    };
    let stored = row.and_then(|p| p.name.clone());
    let listed_name = declared.member_names.get(&principal);
    // Calling someone what profile.yaml already calls them records nothing.
    let given = ask
        .name
        .as_deref()
        .and_then(display_name)
        .filter(|given| stored.is_some() || listed_name != Some(given));
    // What the row keeps, never a copy of the profile's name, so that editing that one still shows.
    // A knock names only someone who is not a member; a member keeps the name they have.
    let kept = given.clone().or_else(|| stored.clone()).or_else(|| {
        (member.is_none() && listed_name.is_none())
            .then(|| knock_name(book, &principal).cloned())
            .flatten()
    });
    let name = kept.clone().or_else(|| listed_name.cloned());

    let held = held_scopes(&current, &principal);
    let same_levels = ask.features.iter().all(|(id, level)| {
        declared
            .features
            .get(id)
            .is_some_and(|f| f.standing(&held) == level.as_str())
    });
    let renamed = given.is_some() && given != stored;
    if member.is_some() && role.is_none() && !renamed && same_levels {
        return Err(Refusal::Unchanged);
    }

    let mut card = header(book, &principal, name.as_ref());
    let change = match (member, blocked) {
        (None, false) => Some("adds a new person".to_owned()),
        (None, true) => Some("unblocks".to_owned()),
        (Some(old), _) if role.is_some() => Some(format!(
            "role: {} → {}",
            old.iter().cloned().collect::<Vec<_>>().join(", "),
            role.as_deref().unwrap_or_default()
        )),
        (Some(_), _) if renamed => Some("names them".to_owned()),
        _ => None,
    };
    if let Some(change) = change {
        card.insert(CARD_CHANGE.to_owned(), change);
    }
    if let Some(role) = &role {
        card.insert(CARD_ROLE.to_owned(), role.clone());
    }
    let roles = match (&role, blocked) {
        (Some(role), _) => Some(BTreeSet::from([role.clone()])),
        (None, true) if listed => None,
        (None, _) => row.and_then(|p| p.roles.clone()),
    };
    let write_person = role.is_some() || blocked || renamed || (row.is_none() && !listed);
    let person = write_person.then_some(Person { name: kept, roles });
    let edit = Edit::Set {
        person,
        levels: ask.features.clone(),
    };
    access_lines(&mut card, book, &current, &principal, &edit, &ask.features);
    Ok(Plan {
        principal,
        name,
        card,
        edit,
    })
}

/// What revoking `ask` does: lower levels, or (without features) block a profile member or remove an added person.
pub fn revoke(book: &Book, ask: &Ask) -> Result<Plan, Refusal> {
    let declared = &*book.declared;
    check_features(declared, &ask.features, true)?;
    let principal = resolve(book, &ask.person, Action::Revoke)?;
    guard(declared, &principal)?;
    let current = overlay(declared, &book.rows).unwrap_or_else(|| declared.clone());
    let listed = declared.members.contains_key(&principal);
    let row = book.rows.people.get(&principal);
    if !listed && row.is_none() && !book.rows.levels.contains_key(&principal) {
        return Err(Refusal::NotAMember);
    }
    let name = book
        .recorded_name(&principal)
        .or_else(|| knock_name(book, &principal))
        .cloned();
    let mut card = header(book, &principal, name.as_ref());
    let edit = if ask.features.is_empty() {
        if listed {
            if !current.members.contains_key(&principal) {
                return Err(Refusal::Unchanged);
            }
            card.insert(CARD_CHANGE.to_owned(), "blocks".to_owned());
            Edit::Block {
                name: row.and_then(|p| p.name.clone()),
            }
        } else {
            card.insert(CARD_CHANGE.to_owned(), "removes".to_owned());
            Edit::Remove
        }
    } else {
        if !current.members.contains_key(&principal) {
            return Err(Refusal::Unchanged);
        }
        lower(declared, &current, &principal, &ask.features)?;
        let rows = book.rows.levels.get(&principal);
        if ask
            .features
            .iter()
            .all(|(id, level)| rows.and_then(|r| r.get(id)) == Some(level))
        {
            return Err(Refusal::Unchanged);
        }
        Edit::Set {
            person: None,
            levels: ask.features.clone(),
        }
    };
    access_lines(&mut card, book, &current, &principal, &edit, &ask.features);
    Ok(Plan {
        principal,
        name,
        card,
        edit,
    })
}

/// Refuses levels that would hand out a scope the person does not hold now.
fn lower(
    declared: &Snapshot,
    current: &Snapshot,
    principal: &PrincipalId,
    features: &BTreeMap<String, Level>,
) -> Result<(), Refusal> {
    let held = held_scopes(current, principal);
    let mut after = held.clone();
    apply_levels(&mut after, &declared.features, features);
    let raised: Vec<String> = features
        .keys()
        .filter_map(|id| declared.features.get(id))
        .filter(|f| f.scopes().any(|s| after.contains(s) && !held.contains(s)))
        .map(|f| f.title.clone())
        .collect();
    if raised.is_empty() {
        Ok(())
    } else {
        Err(Refusal::Raises(raised))
    }
}

#[cfg(test)]
mod tests;
