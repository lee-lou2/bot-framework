//! Backfills archived `BOTPROFILE2` profile bundles into PostgreSQL (`bot profile-bundle put`).
use crate::settings::Settings;
use bot_core::{port::Error, profile::ProfileBundles};
use bot_profile::{Limits, read_bundle};
use bot_store::{Config, Store};
use std::path::Path;

pub async fn put(settings: &Settings, dir: &Path) -> Result<(), String> {
    let (profile, revision, bundle) = read_bundle(dir, &Limits::default())
        .map_err(|report| format!("failed to validate profile directory:\n{report}"))?;
    let url = settings
        .database_url
        .as_deref()
        .ok_or("BOT_DATABASE_URL is required (PostgreSQL connection URL)")?;
    let store = Store::connect(url, Config::default())
        .await
        .map_err(|_| "failed to connect to store")?;
    store
        .migrate()
        .await
        .map_err(|_| "failed to run store migrations")?;
    store
        .put_bundle(profile.clone(), revision.clone(), bundle)
        .await
        .map_err(|error| match error {
            Error::Conflict => {
                "store already holds a different bundle under the same revision — store may be corrupted"
            }
            Error::Unavailable => "store is unavailable",
            _ => "store rejected the profile bundle",
        })?;
    println!(
        "Stored bundle for profile {} revision {} (unchanged if already present)",
        profile.0, revision.0
    );
    Ok(())
}
