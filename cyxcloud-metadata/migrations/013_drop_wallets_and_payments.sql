-- CyxCloud has no token, staking, wallets or on-chain payments. Drop what
-- migrations 001, 004 and 005 made for them and the code no longer reads:
-- the node payment epochs (uptime per epoch, slashing events, epoch state),
-- their summary view, and the wallet columns of nodes and users.
-- Safe to run where any of these is already gone.

DROP VIEW IF EXISTS node_uptime_summary;

DROP TABLE IF EXISTS node_epoch_uptime;
DROP TABLE IF EXISTS node_slashing_events;
DROP TABLE IF EXISTS payment_epochs;

DROP INDEX IF EXISTS idx_nodes_wallet;
ALTER TABLE nodes DROP COLUMN IF EXISTS wallet_address;

-- Dropping the column also drops its UNIQUE constraint.
DROP INDEX IF EXISTS idx_users_wallet;
ALTER TABLE users DROP COLUMN IF EXISTS wallet_address;
