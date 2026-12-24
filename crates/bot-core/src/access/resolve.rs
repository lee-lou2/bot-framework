//! Which person a request means: a principal as given, else the one person with that name.
//!
//! Anyone can choose the name they knock with, so it never stands in for an ID or for a member nobody has named.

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
    // Nor is anything that reads like an ID: someone could have taken it as their name.
    if reads_as_id(text) {
        return Err(Refusal::UnknownPerson(first(everyone)));
    }
    let wanted = text.to_lowercase();
    let named = |name: &String| name.to_lowercase() == wanted;
    let found: Vec<&Candidate> = everyone
        .iter()
        .filter(|c| c.name.as_ref().is_some_and(named))
        .collect();
    // A super admin is never offered as a candidate, but their name is taken all the same.
    let admins = &book.declared.super_admins;
    let taken = admins
        .iter()
        .any(|p| book.recorded_name(p).is_some_and(named));
    match found.as_slice() {
        [one] if !taken => match could_be_unnamed(book, one, action) {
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

/// Only digits, a chat user ID, or anything with `:`.
fn reads_as_id(text: &str) -> bool {
    is_user_id(text, 6) || text.contains(':') || text.chars().all(char::is_numeric)
}

/// Where a principal lives: its kind, with the workspace where IDs belong to one.
fn surface(principal: &PrincipalId) -> &str {
    match principal.0.split_once('/') {
        Some((surface, _)) => surface,
        None => principal.0.split(':').next().unwrap_or_default(),
    }
}

/// When `one` matched only by the name they knocked with: everyone to choose from instead, if a profile member
/// with no name on record could be meant. A grant worries about members on the same surface, a revoke about any.
fn could_be_unnamed(book: &Book, one: &Candidate, action: Action) -> Option<Vec<Candidate>> {
    if book.recorded_name(&one.principal).is_some() {
        return None;
    }
    let unnamed: Vec<Candidate> = book
        .declared
        .members
        .keys()
        .filter(|p| manageable(&book.declared, p) && book.recorded_name(p).is_none())
        .filter(|p| action == Action::Revoke || surface(p) == surface(&one.principal))
        .map(|principal| Candidate {
            principal: principal.clone(),
            name: None,
            source: Source::Profile,
        })
        .collect();
    if unnamed.is_empty() {
        return None;
    }
    let others = unnamed.into_iter().filter(|c| c.principal != one.principal);
    Some(first(std::iter::once(one.clone()).chain(others).collect()))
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
