//! Which person a request means: a principal as given, else the one person with that name.
//!
//! Only `profile.yaml` names are the operator's; a knock or row name came from chat, where anyone picks their own,
//! so it never stands in for an ID and alone is not enough to take access from someone beside a profile member.

use super::{
    Action, Book, manageable,
    plan::{Candidate, Refusal, Source},
};
use crate::{
    id::PrincipalId,
    identity::{identity_kind, is_user_id},
};
use std::collections::BTreeSet;

/// Most candidates listed when a name does not point at one person.
const MAX_CANDIDATES: usize = 20;

pub(super) fn resolve(book: &Book, person: &str, action: Action) -> Result<PrincipalId, Refusal> {
    // A principal is never looked up as a name, with or without the `@` people put before it.
    let text = person.trim().trim_start_matches('@').trim();
    if identity_kind(text).is_some() {
        return Ok(PrincipalId(text.to_owned()));
    }
    let everyone = candidates(book);
    // Nor are digits or `kind:value` text: someone could have taken another's ID as their name.
    if text.contains(':') || text.chars().all(char::is_numeric) {
        return Err(Refusal::UnknownPerson(first(everyone)));
    }
    let wanted = text.to_lowercase();
    let named = |name: &String| name.to_lowercase() == wanted;
    let listed = |p: &PrincipalId| book.declared.member_names.get(p).is_some_and(named);
    // Shaped like a chat user ID, it matches only a name the operator wrote.
    let id_shaped = is_user_id(text, 6);
    let found: Vec<&Candidate> = everyone
        .iter()
        .filter(|c| c.name.as_ref().is_some_and(named) && (!id_shaped || listed(&c.principal)))
        .collect();
    // A super admin is never offered as a candidate, but their name is taken all the same.
    let admins = &book.declared.super_admins;
    let taken = admins
        .iter()
        .any(|p| book.recorded_name(p).is_some_and(named) && (!id_shaped || listed(p)));
    match found.as_slice() {
        [one] if !taken => match rather_ask(book, one, action, listed(&one.principal)) {
            Some(meant) => Err(Refusal::NameUnverified(meant)),
            None => Ok(one.principal.clone()),
        },
        [] if taken => Err(Refusal::SuperAdmin),
        [] => Err(Refusal::UnknownPerson(first(everyone))),
        many => Err(Refusal::Ambiguous(first(
            many.iter().map(|c| (*c).clone()).collect(),
        ))),
    }
}

fn first(mut list: Vec<Candidate>) -> Vec<Candidate> {
    list.truncate(MAX_CANDIDATES);
    list
}

/// Where a principal lives: its kind, with the workspace where IDs belong to one.
fn surface(principal: &PrincipalId) -> &str {
    match principal.0.split_once('/') {
        Some((surface, _)) => surface,
        None => principal.0.split(':').next().unwrap_or_default(),
    }
}

/// Everyone to choose from instead of `one`, when a name from chat points at them and a profile member of the same
/// surface could be meant. A revoke runs without a card, so any such member counts unless `profile.yaml` gives
/// `one` that name; a grant shows its card, so only a knock name beside members with no name on record does.
fn rather_ask(
    book: &Book,
    one: &Candidate,
    action: Action,
    listed: bool,
) -> Option<Vec<Candidate>> {
    let doubtful = |member: &PrincipalId| match action {
        Action::Revoke => !listed,
        Action::Grant => {
            book.recorded_name(&one.principal).is_none() && book.recorded_name(member).is_none()
        }
    };
    let others: Vec<Candidate> = book
        .declared
        .members
        .keys()
        .filter(|p| **p != one.principal && manageable(&book.declared, p))
        .filter(|p| surface(p) == surface(&one.principal) && doubtful(p))
        .map(|principal| Candidate {
            principal: principal.clone(),
            name: book.recorded_name(principal).cloned(),
            source: Source::Profile,
        })
        .collect();
    (!others.is_empty()).then(|| first(std::iter::once(one.clone()).chain(others).collect()))
}

/// Everyone a name can point at: recent knocks first, then people the database holds, then profile members.
fn candidates(book: &Book) -> Vec<Candidate> {
    let mut out: Vec<Candidate> = Vec::new();
    let mut seen: BTreeSet<&PrincipalId> = BTreeSet::new();
    for knock in &book.knocks {
        let stored = book.rows.people.get(&knock.principal);
        if manageable(&book.declared, &knock.principal) && seen.insert(&knock.principal) {
            let name = book.recorded_name(&knock.principal).cloned();
            out.push(Candidate {
                principal: knock.principal.clone(),
                name: name.or_else(|| knock.name.clone()),
                source: match stored {
                    Some(_) => Source::Added,
                    None => Source::Knock,
                },
            });
        }
    }
    for principal in book.rows.people.keys() {
        if manageable(&book.declared, principal) && seen.insert(principal) {
            out.push(Candidate {
                principal: principal.clone(),
                name: book.recorded_name(principal).cloned(),
                source: if book.declared.members.contains_key(principal) {
                    Source::Profile
                } else {
                    Source::Added
                },
            });
        }
    }
    for principal in book.declared.members.keys() {
        if manageable(&book.declared, principal) && seen.insert(principal) {
            out.push(Candidate {
                principal: principal.clone(),
                name: book.recorded_name(principal).cloned(),
                source: Source::Profile,
            });
        }
    }
    out
}

#[cfg(test)]
mod tests;
