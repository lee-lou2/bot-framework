-- Persist host-authenticated per-request knowledge scope (signed HTTP JWT `bot_scope` claim) on root requests.
alter table bot_requests
    add column if not exists knowledge_scope text;
