# Installing rustbucket

## What you need
- A host with Docker and docker compose, a reverse proxy that terminates TLS (Traefik, nginx, Caddy ...) and a
  certificate for the public name. The container speaks plain HTTP on port 8080.
- Clients refuse plain HTTP and self-signed certificates: see [ca-rollout.md](ca-rollout.md) if you use a private CA.
- Disk: files + trash + versions (versions are hard links: they cost space only where contents differ).

## Steps
1. `git clone <repo> && cd rustbucket` and copy `.env.example` to `.env` (set `RUSTBUCKET_HOST`, the public name).
2. Create the two host folders and give them to the container user (uid 10001):
   `mkdir -p db data && sudo chown 10001:$(id -g) db data && sudo chmod 750 db data`
   (the database folder and the data folder are separate so they can live on different disks).
3. `docker compose up -d --build` (compose.yaml is for Traefik on a shared docker network; adapt the labels for another proxy).
4. Create the first administrator (password is read from stdin, never put it on a command line):
   `printf '%s\n' 'a-long-password' | docker compose exec -T server rustbucket user create max --admin --display-name "Max"`
5. Open `https://<host>/` (web UI) or add the account in a Nextcloud client: server address `https://<host>`.

The server runs migrations on start (`RUSTBUCKET_AUTO_MIGRATE=false` to do it by hand with `rustbucket migrate`).
On first start it writes a marker `data/.rustbucket-data`; if the marker is missing while the database has files
(wrong or unmounted data folder), the server **refuses to start** instead of serving an empty tree.

## Configuration (environment variables, or a TOML file with the same keys in lower case)
| Variable | Default | Meaning |
|---|---|---|
| `RUSTBUCKET_BASE_URL` | none | public URL; used for links and to decide `Secure` cookies and HSTS (`https://...`) |
| `RUSTBUCKET_TRUSTED_PROXIES` | none | comma separated CIDRs whose `X-Forwarded-*` headers are trusted (your proxy's address range) |
| `RUSTBUCKET_LISTEN` | `0.0.0.0:8080` | bind address |
| `RUSTBUCKET_DATABASE_URL` | `sqlite:///db/rustbucket.db` | SQLite file (WAL) |
| `RUSTBUCKET_DATA_DIR` | `/data` | the files (`<user>/files`, `trash`, `versions`, `uploads`, `tmp`; `.appdata` = preview cache) |
| `RUSTBUCKET_MAX_FILE_SIZE` | `1073741824` | largest file in bytes (0 = unlimited); applies to plain and chunked uploads |
| `RUSTBUCKET_WRITE_LIMIT` | `64` | write requests (PUT, MKCOL, DELETE, MOVE, COPY, PROPPATCH) served at the same time, all users together; the surplus waits 3 s, then gets 503 + `Retry-After` (0 = no limit) |
| `RUSTBUCKET_WRITE_LIMIT_PER_USER` | `8` | the same per user (the user name of the Basic auth header); the surplus gets 503 at once (0 = no limit) |
| `RUSTBUCKET_UPLOAD_IDLE_SECS` | `60` | a PUT body that sends no byte for this long is aborted and its temp file removed (0 = no limit) |
| `RUSTBUCKET_QUERY_TIMEOUT_SECS` | `120` | longest PROPFIND / REPORT / SEARCH; MOVE/COPY/DELETE/MKCOL get five times that (0 = no limit) |
| `RUSTBUCKET_SCAN_INTERVAL_MINS` | `10` | background scan that picks up files copied into the data folder by hand (like `rustbucket scan`, but without the write lock when nothing changed); 0 = off |
| `RUSTBUCKET_SCAN_WINDOW` | `05:59-23:59` | `HH:MM-HH:MM` in the server's local time (a window over midnight like `22:00-06:00` works) in which the background scan runs. The zone comes from the container variable `TZ` (e.g. `TZ=Europe/Berlin` in the compose file; the image ships tzdata). Without `TZ` the container runs in UTC. The startup log line `background scan on` names the zone in use |
| `RUSTBUCKET_SCAN_SETTLE_SECS` | `60` | a file modified less than this long ago is left for the next round (a copy may still be running) |
| `RUSTBUCKET_TRASH_RETENTION_DAYS` | `30` | days a deleted item stays in the trash (0 = until emptied) |
| `RUSTBUCKET_VERSION_RETENTION_DAYS` | `90` | days an old version is kept (0 = no age limit) |
| `RUSTBUCKET_VERSIONS_MAX` | `50` | old versions kept per file |
| `RUSTBUCKET_METRICS_TOKEN` | unset | enables `GET /metrics` for `Authorization: Bearer <token>` (404 while unset) |
| `RUSTBUCKET_LOG_JSON` | `true` | JSON log lines |
| `RUSTBUCKET_AUTO_MIGRATE` | `true` | run migrations on start |

## Layout on disk
```
db/rustbucket.db            the index (+ -wal/-shm while running; db/backups/ holds `rustbucket backup` snapshots)
data/.rustbucket-data       marker
data/<user>/files/...       the files, under their real names (back these up, they are the truth)
data/<user>/trash/<id>/     trashed items            data/<user>/versions/<fileid>/<mtime>   old versions (hard links)
data/<user>/uploads|tmp/    chunked uploads in flight / temporary files (cleaned up automatically)
data/.appdata/preview/      preview cache (can be deleted any time)
```
Files copied into `data/<user>/files/` by hand are picked up by `rustbucket scan` (see [admin-cli.md](admin-cli.md)).
