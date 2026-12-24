//! `bot access`: read and change database-kept access from the terminal, for when chat cannot.

use crate::{
    cli::{AccessAction, AccessArgs},
    load::load,
    serve::access::AccessCatalog,
    settings::Settings,
    term,
};
use bot_core::{
    access::{
        AccessBook, AccessStore, Action, Book, Change, Level,
        directory::{people, waiting},
        plan::{self, Ask, Plan, Refusal},
    },
    id::ProfileId,
    port::Error,
};
use bot_gateway::cli::socket::current_uid;
use bot_store::{Config, Store};
use std::{
    collections::BTreeMap,
    sync::Arc,
    time::{SystemTime, UNIX_EPOCH},
};

pub async fn run(settings: &Settings, args: AccessArgs) -> Result<(), String> {
    let url = settings
        .database_url
        .as_deref()
        .ok_or("BOT_DATABASE_URL is required for `bot access`")?;
    let store = Store::connect(url, Config::default())
        .await
        .map_err(|_| "failed to connect to PostgreSQL store".to_owned())?;
    store
        .migrate()
        .await
        .map_err(|_| "failed to run store migrations".to_owned())?;
    let loaded = load(settings)?;
    let store = Arc::new(store);
    let book_source = AccessCatalog::new(loaded.registry.clone(), store as Arc<dyn AccessStore>);
    let actor = format!(
        "cli:uid:{}",
        current_uid().map_err(|_| "cannot determine current uid".to_owned())?
    );
    let profile = ProfileId(match &args.action {
        AccessAction::List { profile }
        | AccessAction::Grant { profile, .. }
        | AccessAction::Revoke { profile, .. } => profile.clone(),
    });
    let book = book_source
        .read(&profile)
        .await
        .map_err(|error| match error {
            Error::Missing => format!("no profile named {} under BOT_PROFILES", profile.0),
            other => format!("failed to read access rows: {other:?}"),
        })?;
    if book.declared.features.is_empty() {
        return Err(format!(
            "profile {} declares no `features`, so its access is set in profile.yaml",
            profile.0
        ));
    }
    let (action, ask) = match args.action {
        AccessAction::List { .. } => {
            print!("{}", term::plain(&listing(&book)));
            return Ok(());
        }
        AccessAction::Grant {
            person,
            name,
            role,
            features,
            ..
        } => (
            Action::Grant,
            Ask {
                person,
                name,
                role,
                features: levels(&features)?,
            },
        ),
        AccessAction::Revoke {
            person, features, ..
        } => (
            Action::Revoke,
            Ask {
                person,
                features: levels(&features)?,
                ..Ask::default()
            },
        ),
    };
    let planned = match action {
        Action::Grant => plan::grant(&book, &ask),
        Action::Revoke => plan::revoke(&book, &ask),
    };
    let planned = match planned {
        Ok(planned) => planned,
        Err(Refusal::Unchanged) => {
            println!("Nothing to change: {}", Refusal::Unchanged.message());
            return Ok(());
        }
        Err(refusal) => return Err(explain(&refusal)),
    };
    let shown = describe(&planned);
    book_source
        .write(Change {
            profile,
            expected: book.rows.version,
            actor,
            principal: planned.principal,
            action,
            edit: planned.edit,
        })
        .await
        .map_err(|error| match error {
            Error::Conflict => "access changed meanwhile; run the command again".to_owned(),
            other => format!("failed to write the change: {other:?}"),
        })?;
    print!("{}", term::plain(&shown));
    Ok(())
}

/// `<feature>=<level>` pairs; a feature named twice is a mistake.
fn levels(items: &[String]) -> Result<BTreeMap<String, Level>, String> {
    let mut out = BTreeMap::new();
    for item in items {
        let (feature, level) = item
            .split_once('=')
            .and_then(|(f, l)| Some((f.trim(), Level::parse(l.trim())?)))
            .ok_or_else(|| format!("--feature takes <feature>=none|read|write, not `{item}`"))?;
        if out.insert(feature.to_owned(), level).is_some() {
            return Err(format!("--feature names `{feature}` twice"));
        }
    }
    Ok(out)
}

fn explain(refusal: &Refusal) -> String {
    let mut out = refusal.message();
    for c in refusal.candidates().unwrap_or_default() {
        let name = c.name.as_deref().unwrap_or("-");
        out.push_str(&format!(
            "\n  {}  {name}  [{}]",
            c.principal.0,
            c.source.as_str()
        ));
    }
    out
}

fn describe(planned: &Plan) -> String {
    let mut out = "Access updated.\n".to_owned();
    for (label, value) in &planned.card {
        out.push_str(&format!("  {label}: {value}\n"));
    }
    out
}

fn listing(book: &Book) -> String {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX));
    let mut out = "Features:\n".to_owned();
    for (id, f) in &book.declared.features {
        out.push_str(&format!("  {id} ({})\n", f.title));
    }
    out.push_str("People:\n");
    for p in people(book) {
        let roles: Vec<&str> = p.roles.iter().map(String::as_str).collect();
        let mut tags = vec![p.from];
        if p.super_admin {
            tags.push("super admin");
        }
        if p.blocked {
            tags.push("blocked");
        }
        let access: Vec<String> = p
            .access
            .iter()
            .map(|(id, standing)| format!("{id}={standing}"))
            .collect();
        out.push_str(&format!(
            "  {}  {}  roles: {}  [{}]  {}\n",
            p.principal.0,
            p.name.as_deref().unwrap_or("-"),
            if roles.is_empty() {
                "-".to_owned()
            } else {
                roles.join(", ")
            },
            tags.join(", "),
            access.join(" "),
        ));
    }
    let knocks = waiting(book);
    if !knocks.is_empty() {
        out.push_str("Waiting (messaged the bot without access; names are unverified):\n");
    }
    for k in knocks {
        let minutes = now.saturating_sub(k.last_seen_ms).max(0) / 60_000;
        out.push_str(&format!(
            "  {}  {}  {} time(s), last {minutes} minute(s) ago\n",
            k.principal.0,
            k.name.as_deref().unwrap_or("-"),
            k.count
        ));
    }
    out
}
