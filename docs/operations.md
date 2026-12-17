# Operations

- **Health:** `GET /health` (200 + `{"status":"ok"}` when the database answers) and `rustbucket healthcheck`;
  `GET /status.php` is the Nextcloud status document clients read first.
- **Logs:** one JSON line per request (method, uri, status, latency) and warnings/errors on stdout:
  `make logs` (`docker logs -f rustbucket`). No file contents or credentials are logged.
- **Metrics:** set `RUSTBUCKET_METRICS_TOKEN`, then `curl -H "Authorization: Bearer <token>" https://host/metrics`:
  Prometheus text with response counters by class, in-flight requests, request time, 401/403/429 count, uptime,
  users/files/shares/trash/sessions, free bytes on the data volume. Alert on `rustbucket_data_free_bytes`,
  a growing `rustbucket_http_responses_total{class="5xx"}` and a burst of `rustbucket_http_rejected_total`.
- **Disk space:** files + trash (default 30 days) + versions. Free space shows in `/metrics`; `rustbucket trash list <uid>`
  and `rustbucket trash empty <uid>` give it back; lower `RUSTBUCKET_TRASH_RETENTION_DAYS` / `VERSIONS_MAX` if needed.
- **Throttling:** 5 failed logins per client IP and 10 minutes, then 429 for the rest of the window (also for the web
  login and the password check of the settings page). Password hashing runs on at most 4 threads at a time.
- **Limits and deadlines:** write requests are capped (`RUSTBUCKET_WRITE_LIMIT`, `_PER_USER`): the surplus gets `503` + `Retry-After`, which sync
  clients retry. An upload that stops sending bytes is aborted after `RUSTBUCKET_UPLOAD_IDLE_SECS` (a slow but steady upload is never cut);
  PROPFIND/REPORT/SEARCH have a deadline (`RUSTBUCKET_QUERY_TIMEOUT_SECS`). A client that vanishes mid-upload cancels the request and its temp file is removed at once.
- **What is the server doing right now:** `rustbucket requests` (`docker exec rustbucket rustbucket requests`; needs `RUSTBUCKET_METRICS_TOKEN`) lists
  the requests in flight, oldest first, with age, method, user, path and user agent. The same list is `GET /metrics/requests` (same token).
  `/metrics` has `rustbucket_http_oldest_request_seconds` (alert when it stays above a few minutes), `_client_closed_total` (client gave up, like nginx 499),
  `_overloaded_total` (503 from the write limits), `_upload_idle_timeouts_total`, `_deadline_timeouts_total` and `rustbucket_write_requests_busy`.
  Example alert (Prometheus): `rustbucket_http_oldest_request_seconds > 600` for 5 minutes.
- **Access log:** one line per request with `target":"access"`: method, path (capped; one-time secrets cut), claimed Basic-auth user (`""` for browser sessions), user agent, status
  (499 = the client left before the response) and `ms`.
- **Container limits:** `make run` starts the container with `--memory 1g` (`MEMORY=`), `--pids-limit 512` and a rotating log (10 x 20 MB); add `--cpus` on a shared host. The image `HEALTHCHECK`
  (`/health`) fails when the database does not answer or the data volume does not accept a write.
- **Restart without losing the evidence:** save the log first (`docker logs rustbucket > rustbucket-$(date +%F-%H%M).log`), then `make restart`
  (`docker restart`: the container and its log stay); do not remove the container for this.
- **Load test:** `scripts/e2e_mrt.sh` (local only, several GB of disk): an "MRT export" of about 1.4 GB in thousands of small, deeply nested files uploaded
  by one client while two others keep syncing, then an aborted and resumed run. It refuses to run against a remote docker.
- **Large uploads:** chunked upload (`/remote.php/dav/uploads`) keeps chunks under `data/<user>/uploads`; abandoned ones are
  removed after 24 hours. Your proxy must allow long requests and large bodies (no body size limit, generous timeouts).

## Troubleshooting
| Symptom | Look at |
|---|---|
| client says "connection problem" right after login | the proxy/CA: [ca-rollout.md](ca-rollout.md); `curl -v https://host/status.php` |
| server does not start: "data folder ... marker missing" | the data volume is not mounted (or a wrong one); fix the mount, do **not** create the marker by hand unless you are sure |
| files added by hand are not visible | `rustbucket scan <uid>` |
| a file is in the list but 404 on download | it vanished from disk: `rustbucket scan <uid>` |
| "too many failed attempts" (429) | wait 10 minutes; a device with an old password keeps failing - remove and re-add it |
| 413 on upload | `RUSTBUCKET_MAX_FILE_SIZE`, and the proxy's body limit |

## Version and build number
- **Version** (`X.Y.Z`): `version` in `Cargo.toml`. Change it with `make bump-version V=0.2.0` (or `V=patch|minor|major`); that also
  updates the root package entry of `Cargo.lock` and `fuzz/Cargo.lock`. Nothing is committed for you.
- **Build number**: the build date (UTC) and the git commit (`-dirty` when the tree had changes), stamped into the image by
  `make image` / `make run` (docker build args `BUILD_DATE` and `GIT_COMMIT`; a plain `docker build` without them shows `dev`). The **build id** is a
  12-character hash of version, build date and commit: different for every build, equal on every server running that build.
- **Where to see it**: the **Admin** menu in the top bar (administrators only: Users, About, and a line like
  `v0.1.0 20261121-12:34:56 (3d33116)`), the **About** page (`/settings/about`: version, build date, commit, build id, uptime,
  the Nextcloud version reported to clients), `rustbucket version` on the command line, the `rustbucket_build_info` gauge in
  `/metrics` (`version`, `build_date`, `commit`, `build_id` labels) and the image labels `org.opencontainers.image.created` and `.revision`.
- The build id is also in the asset links of every page (`/static/app.js?v=<build id>`), so a browser fetches new scripts and
  styles after every new image even when the version number did not change.

