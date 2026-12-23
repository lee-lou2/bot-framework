//! A set that forgets its oldest entries, for things seen only in this process.
use std::{
    collections::{HashSet, VecDeque},
    hash::Hash,
};

pub(crate) struct Bounded<T> {
    set: HashSet<T>,
    order: VecDeque<T>,
    max: usize,
}

impl<T: Clone + Eq + Hash> Bounded<T> {
    pub(crate) fn new(max: usize) -> Self {
        Self {
            set: HashSet::new(),
            order: VecDeque::new(),
            max,
        }
    }

    /// Returns false when it was already there.
    pub(crate) fn insert(&mut self, item: T) -> bool {
        if !self.set.insert(item.clone()) {
            return false;
        }
        self.order.push_back(item);
        while self.order.len() > self.max {
            if let Some(old) = self.order.pop_front() {
                self.set.remove(&old);
            }
        }
        true
    }

    pub(crate) fn contains(&self, item: &T) -> bool {
        self.set.contains(item)
    }

    pub(crate) fn remove(&mut self, item: &T) {
        if self.set.remove(item) {
            self.order.retain(|kept| kept != item);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn it_reports_repeats_and_forgets_the_oldest() {
        let mut seen = Bounded::new(2);
        assert!(seen.insert("a") && !seen.insert("a"));
        assert!(seen.insert("b") && seen.insert("c"));
        assert!(!seen.contains(&"a") && seen.contains(&"b"));
        seen.remove(&"b");
        assert!(seen.insert("b"));
    }
}
