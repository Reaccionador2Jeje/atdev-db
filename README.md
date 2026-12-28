# AtDev DB

An independent, open-source relational SQL engine by AtDev Dev. It is an experimental alpha with a deliberately small SQL dialect and binary table storage; it is **not yet a production database or PostgreSQL replacement**.

## Features

- Interactive SQL shell.
- `CREATE TABLE`, `INSERT`, `SELECT`, `UPDATE`, and `DELETE`.
- TEXT, INTEGER, REAL, and BOOLEAN values.
- Typed comparisons including `!=` and `<>`. `AND` binds before `OR` in SELECT, UPDATE and DELETE. Parenthesized conditions are unsupported.
- Multi-row INSERT validates every row before saving the table once. Each request is atomic.
- Multi-column ORDER BY, LIMIT and OFFSET. COUNT(*) supports WHERE only.
- Persistent table files, one ADB1 file per table.
- Optional HTTP service for AtDev Cloud.
- Bearer-token protection for non-loopback HTTP deployments.
- Docker image and persistent Docker volume.

## Run the SQL shell

Requires Rust stable (1.89+ on Linux):

```sh
cargo run
```

Set a custom data directory with `ATDEV_DB_PATH=./data`.

## Run locally as an HTTP service

For local development, loopback binding is the default and a token is optional:

```sh
ATDEV_DB_BIND=127.0.0.1:8788 cargo run -- --server
```

- `GET /health` is public.
- `POST /v1/query` accepts JSON: `{"database":"user_project","sql":"SELECT * FROM notes"}`.
- If `ATDEV_DB_TOKEN` is set, send `Authorization: Bearer <token>`.
- Binding to a non-loopback interface requires `ATDEV_DB_TOKEN`.
- HTTP request bodies are limited to 1 MiB and SQL statements to 10,000 bytes.

The API is intended to sit behind AtDev Cloud or a private reverse proxy. Do not expose the service publicly without HTTPS, a strong token, backups, and network-level protections.

## Docker Compose

```sh
cp .env.example .env
# Replace ATDEV_DB_TOKEN with a long random secret.
docker compose up -d --build
```

The container listens internally on port 8788; Compose publishes it only on host loopback at `127.0.0.1:8788`. Data persists in the `atdev-db-data` named volume.

To connect AtDev Cloud, configure its Worker secrets:

- `ATDEV_DB_URL`: HTTPS URL of a reverse proxy that reaches this service.
- `ATDEV_DB_TOKEN`: exactly the same secret as the service's environment variable.

Never commit the real token or expose the raw container port to the public internet.

## SQL example

```sql
CREATE TABLE users (id INTEGER, name TEXT, active BOOLEAN);
INSERT INTO users VALUES (1, 'Cris', true);
INSERT INTO users VALUES (20, 'Ana', true), (21, 'Max', false);
SELECT name FROM users WHERE active=true AND id>=1 ORDER BY name ASC, id DESC LIMIT 10 OFFSET 0;
SELECT COUNT(*) FROM users WHERE active=false;
UPDATE users SET active = false WHERE id = 1;
DELETE FROM users WHERE id = 1;
```

End the shell with `.exit`.

## Architecture and portability

- `parser`: SQL tokenizer.
- `engine`: statement execution.
- `storage`: binary table persistence.
- Docker/Podman-compatible OCI container.
- Data is stored under `ATDEV_DB_PATH`; copy the directory or volume while the service is stopped to back it up.

## Storage and transactions (experimental)

Back up the entire stopped database before upgrading. Legacy JSON tables are read until first modified. The new .adb file then takes precedence. Original JSON files become stale. Never run an older binary against migrated data.

Each shell line or HTTP request runs under an exclusive database file lock, including reads. Send a transaction in one line. Errors discard staged changes before journal publication.

```sql
CREATE TABLE items (id INTEGER PRIMARY KEY, title TEXT);
BEGIN; INSERT INTO items VALUES (1,'one'); UPDATE items SET title='first' WHERE id=1; COMMIT;
BEGIN; DELETE FROM items; ROLLBACK;
```

One inline primary key per table (INTEGER, TEXT or BOOLEAN). Equality queries use a bulk-loaded in-memory B+ tree rebuilt from the full table. No persistent index or page cache yet.

ADB1 stores a JSON schema, tagged binary cells and a checksum. AWL1 stores full changed table images. Commit syncs and renames .commit.wal before installing table images. The next request replays a pending journal. A damaged journal blocks access. Preserve it for diagnosis. On I/O errors during commit, verify the outcome before retrying.

Use a local Linux filesystem supporting file locks, atomic rename and directory fsync. Provision the data directory before use. Memory and disk use scale with complete tables. Power loss and concurrent process stress remain unverified.

## License

MIT

## Walletie compatibility

Walletie owns its wallet balances and transaction ledger. AtDev DB must not write directly to those tables. See [the Walletie integration boundary](docs/WALLETIE_INTEGRATION.md).
