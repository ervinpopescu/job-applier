# Rust/Python API parity contract

`api-routes.json` contains the captured `app.openapi()` document merged with
non-OpenAPI routes from FastAPI's `app.routes`. `fixtures/python-goldens.json`
contains responses captured through FastAPI's `TestClient` using the contract
seed (two application rows and output files). These are Python observations, not
Rust-generated fixtures. The volatility paths are annotations; consumers should
ignore only those fields when comparing captured responses.

The `app_one` artifact seed includes `APPLY_HERE.txt` matching its database URL.
The mark-done capture requires that URL to update the existing row rather than
create a second record; the export golden includes the seeded file. Two stable
notification rows cover unread filtering and the `after` cursor.

To refresh from the historical Python revision `c2b9b7c` (the last commit containing both `src/job_applier/` and `contract/capture_python.py`), check it out in a detached worktree, run its capture script into `contract/`, and verify parity against Rust (ensure `frontend/dist` is absent before running `contract_parity`):

```sh
git worktree add --detach /tmp/ja-python c2b9b7c
uv venv /tmp/ja-python-venv
uv pip install -e /tmp/ja-python httpx --python /tmp/ja-python-venv/bin/python
/tmp/ja-python-venv/bin/python /tmp/ja-python/contract/capture_python.py /tmp/ja-python --output contract
git worktree remove --force /tmp/ja-python
cargo test -p job-applier-web --test contract_parity
```

The Python capture script was removed after the Rust cutover; do not regenerate fixture artifacts from a Rust response. `rust-openapi-extensions.json` is a hand-maintained RFC 7396 merge patch applied when serving `GET /openapi.json` so Rust-only extensions stay published without editing historical Python captures.

`cargo test -p job-applier-web --test contract_parity` replays every Python
response fixture against the Rust router, comparing status, recursive JSON
structure/types/values, and exact text. ZIP response bodies are base64-captured;
the replay compares archive member names, exact nonvolatile member contents,
manifest fields, and SQLite schema/table row counts. Only paths explicitly
marked volatile in each fixture are ignored. The test seed uses the same two
application rows and output files as the original Python capture seed in a temporary directory.

`pending-fixtures.json` is a temporary parity ratchet: every failing fixture
must be listed with a concrete mismatch reason, and the test fails if an
unlisted fixture fails or if a listed fixture starts passing. Remove each
entry as its mismatch is fixed. `known-gaps.json` remains the route-level list
of APIs not represented in Rust; the route inventory test requires each route
to be implemented or listed there.

`intentional-divergences.json` records security fixes and native schema changes
that intentionally differ from Python captures. The replay still compares every
other field strictly; listed JSON paths check their declared safe-output
predicate, and listed archive migrations accept only the exact declared
migration, columns, and table structure while comparing all preexisting schema
and rows. The test fails if a divergence entry is unused. The current entries
remove Python's text-matched Apply click from the application bookmarklet and
allow Rust migration 9's worker-only quiescence acknowledgement schema.

Portable imports are capped at a 100 MiB request body/compressed ZIP, 10,000
archive members, 500 MiB expanded total, and 100 MiB per expanded member. These
limits are centralized in `crates/core/src/sync.rs` and applied while streaming
archive contents.

## Intentional divergences

- Rust service mode refuses an explicit `CF_ACCESS_ENABLED=false` unless the operator also sets the break-glass `JOB_APPLIER_ALLOW_INSECURE_NO_ACCESS=true`, and logs an error when that insecure override is used. Python currently permits explicitly disabling Access in service mode; Rust is intentionally fail-closed here. An unset Access setting defaults to enabled in both service implementations.
- Rust fill-only is an Offline Fill Preview, unlike Python's live form fill: the live page remains read-only and receives no candidate data or CV, and a sanitized snapshot is filled in an isolated offline browser page. Only the offline screenshot and structured field proposal report are written to application artifacts; the operator completes the real application manually or through the existing assistant snippet/bookmarklet. The job result is `filled_only` and records `offline_preview_ready`.
- The Rust worker requires HTTPS and a proxy for live navigation. Provider redirect grants require a parsed supported ATS host and route; other originals retain exact-origin access. The offline preview page has JavaScript denied by CSP and intercepts all requests for failure. This can block ATS pages that load third-party resources.
- `/api/auth/login` and `/api/automation/takeover/reopen-auth` return `503 Service Unavailable` until they can launch and confirm a browser through the protected runtime; the web container must not spawn local Chromium.
- The Rust viewer relay requires the client RFB version to exactly match the upstream greeting (`RFB 003.008\n`) and permits only security types 1 (None) or 2 (VNC authentication) that the upstream actually offered. Unsupported versions, unoffered selections, and other security types close the connection. One absolute five-minute/JWT-expiry deadline covers websocket upgrade, upstream connection, and relay; client-to-upstream writes are additionally bounded by manual takeover lease expiry.
- Rust schema migration 9 adds a worker-owned quiescence acknowledgement table and two runtime-control fields. The export parity exception accepts only those exact additions for the SQLite member; all existing schema, migration metadata, and table row counts remain strictly compared.

## Volatile fields

The auth-status `profile_dir` is checkout-specific; parity checks its presence
and string type, not its value. Pipeline logs are time- and run-dependent:
parity checks the array entries' structure and types when present, while
ignoring the captured array length and each entry's `time` and `message` values.
