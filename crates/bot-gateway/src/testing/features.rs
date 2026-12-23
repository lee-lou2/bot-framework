//! Fixture support for profiles that manage access by feature.
use super::Fixture;
use bot_core::access::Feature;

impl Fixture {
    pub fn feature(mut self, id: &str, read: &[&str]) -> Self {
        self.snapshot.features.insert(
            id.into(),
            Feature {
                title: id.into(),
                read: read.iter().map(|s| (*s).to_owned()).collect(),
                write: Default::default(),
            },
        );
        self
    }
}
