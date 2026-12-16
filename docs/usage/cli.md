# The cyxcloud CLI

One binary, one server address, one sign-in.

## Server and sign-in

```
cyxcloud login --server HOST [--email E] [--password-file F]
cyxcloud whoami
cyxcloud logout
cyxcloud config show
cyxcloud config set server HOST
```

- `--server` (or `config set server`) sets every service address at once and
  is remembered in `~/.cyxcloud/config.toml` under `[server] host`:
  - `https://HOST[:PORT]`: a front door (`front.md`) with TLS, every service
    at that one URL;
  - `http://HOST:PORT`: a front door without TLS (local, LAN; the local one
    is `http://HOST:8000`);
  - `HOST` (or `http://HOST` without a port): no front door, the three
    services on their own ports (gateway HTTP `:8180`, gateway gRPC
    `:50060`, sign-in `:3002`).
  The separate keys (`gateway.http_url`, `gateway.grpc_url`, `auth.api_url`)
  can still be set one by one.
- Plain `http://` (and a bare `HOST`) is allowed only to this machine or a
  private network: loopback, 10/8, 172.16/12, 192.168/16, 169.254/16,
  100.64/10, fc00::/7, fe80::/10, and LAN names (one label like `hp-linux`, or
  `.local`, `.lan`, `.internal`, `.home.arpa`). Anything else is refused
  with "use the server's https:// address": a sign-in token would cross the
  internet unencrypted. Setting a plain LAN server prints a one-line note.
- A server whose certificate comes from a private CA (a test server, see
  `tls.md`): `cyxcloud login --server https://HOST --ca-cert ca.crt`. The CA
  is saved with the server (`[server] ca_cert`, an absolute path) and used
  by every command, for gRPC, the gateway and sign-in, and by
  `cyxcloud node init` for the node. When it is set, only that CA is
  trusted for the server, not the public ones. `cyxcloud config set
  server.ca_cert PATH` changes it, an empty value clears it, and changing
  the server clears it too. `--ca-cert` (or `CYXCLOUD_CA_CERT`) on any
  command overrides it for that command. There is no switch that skips
  certificate checks.
- Changing the server drops the old sign-in: a sign-in belongs to the server
  that issued it.
- The password is prompted for, or read from the first line of
  `--password-file` (scripts). It never goes on the command line.
- `~/.cyxcloud/credentials.json` is owner-only on every OS. Its expiry is the
  token's own `exp` claim.

## Storage node

See `node.md`: `cyxcloud node init | start | stop | status | logs | sign-in`.

## Health

`cyxcloud doctor` checks the path from this machine to the server and the node
on this machine, and says what to do; it exits 0 (all fine, warnings included),
1 (something for you to fix) or 2 (the server cannot be reached).

## Exit codes

Every command uses the same codes, so a script (or the Engine) can tell who has
to act:

| Code | Meaning |
| --- | --- |
| 0 | Done (also `--help` and `--version`) |
| 1 | You: a wrong argument, not signed in, no such dataset, refused by the server |
| 2 | Network: the server or the node could not be reached in time |
| 3 | Server: the server failed (an internal error, a lost shard), or the node on this machine stopped right after `node start` |

The message on stderr says what happened and what to do next. `node status`
exits 1 when the node is not running.

## Datasets

```
cyxcloud dataset put <FILE|FOLDER>... --name NAME [--description D] [--key-file KEY]
cyxcloud dataset ls [--shared] [--public] [--filter TEXT]
cyxcloud dataset info NAME|ID
cyxcloud dataset get NAME|ID [-o DIR] [--key-file KEY]
cyxcloud dataset rm NAME|ID [--force]
cyxcloud dataset verify ID | share ID --with EMAIL
cyxcloud token create NAME|ID [--ttl 1h]
cyxcloud key new KEYFILE
```

- These are the same datasets the Engine shows under Data Input > CyxCloud:
  both use the gateway's gRPC dataset service.
- `put` uploads each file (every file directly in a folder) in 1 MB pieces with
  its BLAKE3 hash; the gateway checks the bytes against it, then the files
  become one dataset.
- `get` streams each file and checks it against the gateway's SHA-256 before
  it is moved into place (`*.partial` until then). A file name the server sends
  is reduced to its last part, so it cannot write outside the folder.
- A dataset is named by its name or by its id (the first 8 characters are
  enough when they are unique).
- `rm` asks first in a terminal; scripts pass `--force`.
- `token create` prints only the token on stdout (the rest on stderr), for a
  training node; lifetime 1 minute to 30 days.
- `verify` and `share` still use the gateway's REST API (share takes an email
  address).

### Encrypted datasets

A gateway run with a storage key already seals every file before it reaches
the storage nodes (`storage_key.md`); the gateway itself can still read it.
Encrypt files on your machine before they leave it, so the server too holds
only ciphertext:

```
cyxcloud key new ~/keys/medical.key
cyxcloud dataset put scans/ --name medical --key-file ~/keys/medical.key
cyxcloud dataset get medical -o out/ --key-file ~/keys/medical.key
```

- `key new` writes a random 256-bit key, readable by you only, and never
  replaces an existing file. It needs no server or sign-in. **CyxCloud keeps
  no copy: lose the key file and the data cannot be read by anyone.** Back it
  up (a password manager, an encrypted USB stick).
- `put --key-file` encrypts every file (AES-256-GCM in 64 KiB parts, a fresh
  key per file derived from yours; format in `cyxcloud-core/src/sealed_file.rs`). The
  server sees each file's name, its size (plus 0.025 %) and when it was
  uploaded, never its content; its type shows as
  `application/vnd.cyxcloud.sealed`.
- `get --key-file` decrypts as it downloads and checks every part: a wrong
  key, a changed, moved, missing or added part, or a plain file put in place
  of an encrypted one is refused and nothing is written.
- `get` without a key refuses an encrypted file instead of writing
  ciphertext.
- Not yet: the Engine and training nodes cannot read encrypted datasets, and
  you carry the key file yourself.

The older bucket and key commands (`upload`, `download`, `list`, `delete`,
`status`) are gone: they used the gateway's S3 API without a sign-in. The S3
API is now the website's Drive storage and takes a signed-in user's token for
their own bucket only. `cyxcloud doctor` replaces `status`.

`register` creates the account through the API (POST /api/users) and then
signs in; `logout` forgets the local sign-in (the API has no logout route; the
token expires on its own).
