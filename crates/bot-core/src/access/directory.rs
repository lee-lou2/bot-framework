//! Who has what, for `access.list` and `bot access list`: people with their standing per feature, and open knocks.

use super::{Book, Knock, held_scopes, overlay};
use crate::{id::PrincipalId, profile::Snapshot};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Entry {
    pub principal: PrincipalId,
    pub name: Option<String>,
    pub roles: BTreeSet<String>,
    /// `profile`, `profile, changed` (a profile person with rows), or `added`.
    pub from: &'static str,
    pub blocked: bool,
    pub super_admin: bool,
    /// Feature ID to standing (`none`, `read`, `write`, or `partial`).
    pub access: BTreeMap<String, &'static str>,
}

fn current(book: &Book) -> Snapshot {
    overlay(&book.declared, &book.rows).unwrap_or_else(|| (*book.declared).clone())
}

/// Every person the profile or the database names, super admins included; service and API principals are not people.
pub fn people(book: &Book) -> Vec<Entry> {
    let declared = &*book.declared;
    let current = current(book);
    let mut principals: BTreeSet<&PrincipalId> = declared.members.keys().collect();
    principals.extend(book.rows.people.keys());
    principals.extend(book.rows.levels.keys());
    principals
        .into_iter()
        .filter(|p| p.is_human())
        .map(|principal| {
            let row = book.rows.people.get(principal);
            let listed = declared.members.contains_key(principal);
            let changed = row.is_some() || book.rows.levels.contains_key(principal);
            let held = held_scopes(&current, principal);
            Entry {
                principal: principal.clone(),
                name: book.recorded_name(principal).cloned(),
                roles: current.members.get(principal).cloned().unwrap_or_default(),
                from: match (listed, changed) {
                    (true, false) => "profile",
                    (true, true) => "profile, changed",
                    (false, _) => "added",
                },
                blocked: !current.members.contains_key(principal),
                super_admin: declared.is_super_admin(principal),
                access: declared
                    .features
                    .iter()
                    .map(|(id, f)| (id.clone(), f.standing(&held)))
                    .collect(),
            }
        })
        .collect()
}

/// Knocks from people who are still not members, newest first.
pub fn waiting(book: &Book) -> Vec<&Knock> {
    let current = current(book);
    book.knocks
        .iter()
        .filter(|k| !current.members.contains_key(&k.principal))
        .collect()
}
