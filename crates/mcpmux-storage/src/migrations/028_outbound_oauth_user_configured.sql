-- Migration 028: mark user-supplied (pre-registered) outbound OAuth clients
--
-- Remote MCP servers that do not support Dynamic Client Registration (DCR) or
-- Client ID Metadata Documents (CIMD) (e.g. HubSpot) require users to supply a
-- pre-registered client_id (and optional client_secret). Tagging these rows
-- lets the OAuth flow skip CIMD/DCR and prevents automatic deletion or
-- replacement on port changes, token expiry, or invalid_client.
-- 0 = discovered via DCR/CIMD (default for existing rows), 1 = user-configured.
ALTER TABLE outbound_oauth_clients ADD COLUMN user_configured INTEGER NOT NULL DEFAULT 0;
