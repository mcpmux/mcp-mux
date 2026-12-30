-- Migration 029: scope override for pre-registered outbound OAuth clients
--
-- A user-supplied OAuth app is created with its own fixed set of scopes,
-- which can differ from the scopes the server advertises. NULL (default for
-- existing rows) requests the advertised scopes, as before; otherwise the
-- space-separated scopes stored here are requested.
ALTER TABLE outbound_oauth_clients ADD COLUMN scopes TEXT;
