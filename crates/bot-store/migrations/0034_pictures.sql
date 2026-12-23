-- Pictures tool results hand to the person, kept with the call until the root run ends.
create table bot_pictures (
    profile text not null,
    root text not null,
    run text not null,
    call text not null,
    pos int not null check (pos >= 0),
    -- Delivery order over the whole run tree.
    seq bigint generated always as identity,
    mime text not null check (mime in ('image/jpeg', 'image/png', 'image/webp', 'image/gif')),
    data bytea not null,
    created_ms bigint not null default bot_now_ms(),
    primary key (profile, root, run, call, pos),
    foreign key (profile, run) references bot_runs (profile, id) on delete cascade
);
