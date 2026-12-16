-- Migration: files sealed by the gateway before they reach the storage nodes
-- (TOFIX176 phase 3).
--
-- encryption: how the nodes hold the file. Every file stored before this
-- migration is 'plain' (recorded, never guessed from its bytes); a file the
-- gateway seals is 'sealed-v1', with its random data key sealed under the
-- storage master key and the file's id (wrapped_key) and the master key's id
-- (key_id), so a master key can be rotated by re-wrapping these rows only.
--
-- content_hash and size_bytes stay those of the bytes the client sent (what
-- every client checks); chunk_count and chunk_size describe the bytes the
-- nodes hold.
ALTER TABLE files ADD COLUMN IF NOT EXISTS encryption VARCHAR(16) NOT NULL DEFAULT 'plain';
ALTER TABLE files ADD COLUMN IF NOT EXISTS wrapped_key BYTEA;
ALTER TABLE files ADD COLUMN IF NOT EXISTS key_id VARCHAR(64);
-- (every statement can run twice: Postgres' first start runs this folder as
-- init scripts, then the gateway runs it as migrations)
ALTER TABLE files DROP CONSTRAINT IF EXISTS files_encryption_known;
ALTER TABLE files ADD CONSTRAINT files_encryption_known
    CHECK (encryption IN ('plain', 'sealed-v1'));
ALTER TABLE files DROP CONSTRAINT IF EXISTS files_sealed_has_key;
ALTER TABLE files ADD CONSTRAINT files_sealed_has_key
    CHECK (encryption = 'plain' OR (wrapped_key IS NOT NULL AND key_id IS NOT NULL));
CREATE INDEX IF NOT EXISTS idx_files_key_id ON files(key_id) WHERE key_id IS NOT NULL;

-- generation: re-encrypting a stored file writes its new shards as the next
-- generation beside the current one, checks them, then switches the file's
-- generation in one update. Reads take the file's current generation only,
-- so a re-encryption stopped at any point leaves the file readable.
ALTER TABLE files ADD COLUMN IF NOT EXISTS generation INTEGER NOT NULL DEFAULT 0;
ALTER TABLE chunks ADD COLUMN IF NOT EXISTS generation INTEGER NOT NULL DEFAULT 0;
DROP INDEX IF EXISTS idx_chunks_file_position;
CREATE UNIQUE INDEX IF NOT EXISTS idx_chunks_file_position
    ON chunks(file_id, generation, chunk_index, shard_index);
