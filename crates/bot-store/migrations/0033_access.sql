-- Per-person access kept at runtime: people added or re-roled, per-feature levels, their history, and knocks.
create table bot_access_state (
    profile text   primary key,
    version bigint not null check (version >= 0)
);

create table bot_access_people (
    profile    text   not null,
    principal  text   not null,
    name       text,
    -- null keeps the roles profile.yaml gives; an empty array blocks the person.
    roles      text[],
    updated_ms bigint not null default bot_now_ms(),
    primary key (profile, principal)
);

create table bot_access_levels (
    profile    text   not null,
    principal  text   not null,
    feature    text   not null,
    level      text   not null check (level in ('none', 'read', 'write')),
    updated_ms bigint not null default bot_now_ms(),
    primary key (profile, principal, feature)
);

create table bot_access_history (
    id        bigint generated always as identity primary key,
    profile   text   not null,
    principal text   not null,
    actor     text   not null,
    action    text   not null check (action in ('access.grant', 'access.revoke')),
    before    jsonb  not null,
    after     jsonb  not null,
    at_ms     bigint not null default bot_now_ms()
);
create index bot_access_history_person on bot_access_history (profile, principal, id desc);

create table bot_access_knocks (
    profile       text   not null,
    principal     text   not null,
    name          text,
    first_seen_ms bigint not null default bot_now_ms(),
    last_seen_ms  bigint not null default bot_now_ms(),
    count         bigint not null default 1 check (count >= 1),
    primary key (profile, principal)
);
create index bot_access_knocks_recent on bot_access_knocks (profile, last_seen_ms desc);
