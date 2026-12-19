# The storage key (operators)

With a storage key, the gateway seals every file before it cuts it into
shards, so the storage nodes (other people's machines) hold only encrypted
bytes. Each file gets its own random key; that key is sealed under the
storage key (bound to the file's id) and kept in the file's database row.
The format is in `cyxcloud-core/src/sealed_file.rs`.

**Losing the storage key loses every encrypted file.** No one, the operator
included, can read them without it. Make the backup before the first upload.

## Make the key (once)

On the server, as the user the gateway runs as:

```sh
cyxcloud-gateway storage-key new /etc/cyxcloud/storage.key
```

With the gateway in Docker, run the image with the host folder mounted:
`docker compose run --rm --no-deps -v /etc/cyxcloud:/keys gateway storage-key new /keys/storage.key`
(the file is then owned by root, mode 600).

It writes `cyxcloud-storage-key-v1:<64 hex digits>` to a new file readable by
its owner only (mode 600 on Linux and macOS; on Windows an ACL with the owner
alone) and prints the key's **id**, never the key. It never replaces a file
that exists.

## Start the gateway with it

```sh
cyxcloud-gateway --storage-key /etc/cyxcloud/storage.key ...
# or
CYXCLOUD_STORAGE_KEY_FILE=/etc/cyxcloud/storage.key cyxcloud-gateway ...
```

In Docker, mount the file read-only and pass the path, for example
`-v /etc/cyxcloud/storage.key:/run/secrets/storage.key:ro` and
`CYXCLOUD_STORAGE_KEY_FILE=/run/secrets/storage.key`. The file must stay
readable by the container's user and by no one else.

The gateway refuses to start, with a message that says what to do, when:

| Case | Why |
|---|---|
| the file is missing, not a key, or the wrong length | nothing could be sealed or opened |
| others can read the file (group/other bits on Unix; Everyone, Users or Authenticated Users on Windows) | the key is a secret |
| stored files are sealed and no key is given | they could not be read |
| stored files are sealed under another key id | the wrong backup was restored, or a rotation is half done |
| `CYXCLOUD_ENV=production` or `--require-storage-key` (`CYXCLOUD_REQUIRE_STORAGE_KEY=true`) and no key is given | real files must not reach nodes in the clear |

Set `CYXCLOUD_REQUIRE_STORAGE_KEY=true` on every gateway that stores real data,
also one behind a proxy that ends TLS (where `CYXCLOUD_ENV=production`, which
wants TLS in the gateway itself, does not fit). Otherwise a restart that
forgets the key, on a database with no encrypted file yet, would store new
files unencrypted.

At start it logs the key id and `aes_hardware=true|false` (whether the CPU has
AES instructions; the code picks them at run time and works without them,
only slower).

## Back it up

Copy the key file to at least one place off the server that you control
(an encrypted USB stick in a safe, a password manager's file attachment).
Do not mail it, put it in a repository, or store it beside database backups.

Check a copy is the right key without showing it:

```sh
cyxcloud-gateway storage-key check /media/backup/storage.key
# key id 3f2a...
DATABASE_URL=... cyxcloud-gateway storage-key check /media/backup/storage.key
# this is the key: all 1234 encrypted file(s) use it
```

The id is derived one-way from the key; printing it reveals nothing about
the key. Compare it with the id the gateway logs at start.

## Restore

Copy the backup to the configured path, make it owner-only
(`chmod 600 FILE` and `chown` to the gateway's user; on Windows
`icacls FILE /inheritance:r /grant:r "%USERNAME%:F"`), run `storage-key check`
with `DATABASE_URL`, then start the gateway.

## Rotate (move to a new key)

Only the per-file keys in the database are re-sealed; no shard moves.

```sh
cyxcloud-gateway storage-key new /etc/cyxcloud/storage-2.key   # back it up first
# stop the gateway
DATABASE_URL=... cyxcloud-gateway storage-key rewrap --from /etc/cyxcloud/storage.key --to /etc/cyxcloud/storage-2.key
# start the gateway with --storage-key /etc/cyxcloud/storage-2.key
```

`rewrap` works a page of files at a time and can be run again if it stops.
Until it has finished, the gateway refuses to start with either key alone
(the files name two key ids). Keep the old key until the gateway has started
with the new one and `storage-key check` says every file uses it.

## Seal files stored before the key (one-off)

Files uploaded before the gateway had a key stay readable; the database marks
them `plain`. To seal them:

```sh
DATABASE_URL=... cyxcloud-gateway --storage-key /etc/cyxcloud/storage.key reencrypt [--limit N]
```

For each plain file it reads the file, seals it, stores the sealed shards
beside the plain ones, reads them back and checks them against the file's
hash, switches the file to the sealed copy, and only then deletes the plain
shards from their nodes (a shard another file shares is kept; a node removes
a deleted shard's bytes from its disk a few minutes later, `node.md`). It can be
stopped at any point and run again: a file is always readable, and the next
run removes what an interrupted one left. It needs the storage nodes online
and the gateway's node secrets in the database (it loads them as the gateway
does). A file that fails is reported and stays plain; run again after fixing
the cause. Run it with the gateway stopped (the storage nodes stay up). It
can also run while the gateway serves, if the gateway has the same key (a
file uploaded meanwhile is sealed already); then a download that is in
progress at the moment its file switches can fail once and must be retried.

Run the commands where the gateway runs, with its environment
(`DATABASE_URL`, `REDIS_URL`, `JWT_SECRET`, `CYXCLOUD_ENV`), for example
`docker compose run --rm gateway --storage-key /run/secrets/storage.key reencrypt`.
They apply the database migrations first, as the gateway does at start.

A plain shard a node could not delete (node offline) is no longer named by
any row; the node keeps it until shard garbage collection exists.
