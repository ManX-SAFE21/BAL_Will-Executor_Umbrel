# Changelog — Bitcoin After Life Will Executor

All notable changes to this Umbrel app package are documented here.
Format follows [Keep a Changelog](https://keepachangelog.com/en/1.0.0/).

## 0.3.2-umbrel.16

- Dashboard: real value instead of estimates. **Bitcoin protected** (each coin counted once, only
  while unspent, rounded), **Active inheritances** (updates of a plan count as one), **Delivered**,
  fees of the latest versions only, and the date the count starts from. The pusher checks the coins
  on its own node at every block (`value.rs`, table `tbl_value`). "Missed", "Elsewhere" and
  "Protocol value" are gone: they could not be proved.
- Rows without a transaction (placeholders) are no longer listed or counted; nothing is deleted.
- "1/2" and "2/2" only for copies received within one minute.

## 0.3.2-umbrel.15

- Fix: updates of a will (same fee, new date) were shown as fee levels, e.g. "3/10". Only copies
  delivered together with a rising fee are numbered now. Display only: sending is unchanged.

## 0.3.2-umbrel.14

- Dashboard: REJECTED is centred under the two columns of states.

## 0.3.2-umbrel.13

- Dashboard: the two columns of states are aligned, shorter texts.

## 0.3.2-umbrel.12

- Dashboard: the list of states is in two columns (one on small screens).

## 0.3.2-umbrel.11

- Dashboard: a different colour and a fixed number (1-7) for each transaction state, listed in the
  README. The number is the same in every language.

## 0.3.2-umbrel.10

- **Fee levels.** A wallet may leave several copies of the same will (same coins, same heirs), each
  with a higher fee and a later locktime, e.g. 10 sat/vB on the delivery date and 100 sat/vB seven
  days later. The executor now treats them as one inheritance:
  - lower level first, the next one only after the time between their locktimes, also when the
    executor was off and finds them all due together (it used to send them all at once, so the heirs
    paid the highest fee);
  - a level replaced by a later one is left alone while the later one is in the mempool (it used to
    be sent again at every block), and closed after 6 confirmations;
  - statistics count one will and one fee, not one per copy.
  - Any number of levels and any fee. Wills with a single copy behave as before.
  - New columns `will_key` and `first_try` (added at startup). API: `/txlist` returns `level`,
    `levels`, `replaced`. Dashboard: NOT NEEDED state,
    "1/2" and "2/2" next to the state, shorter and aligned list of states.
  - Tested on regtest (Bitcoin Core 32.1) with `scripts/lab/fee-levels.js`.

## [Unreleased]

### Fixed
- **0.3.2-umbrel.9 — no endless re-sending of a rejected will.** In umbrel.8 a will whose
  broadcast is rejected was sent again at every block for as long as its coins stay unspent —
  forever for one that can never be accepted (fee below the relay minimum, bad signature).
  Now:
  - **Backoff** for every retry (fee too low, mempool full, conflict, node down, non-standard,
    and a tx that keeps falling out of the mempool): every block during the first day of
    rejections, then hourly up to a week, then once a day. Never given up — fees can drop
    years later. New columns `retry_since` / `retry_next` (unix s), added on startup by both
    binaries; the pusher selects only rows whose `retry_next` has passed. `retry_since` is
    cleared at the first confirmation, not at acceptance, so a tx that is accepted and evicted
    over and over still backs off.
  - **REJECTED** for consensus-invalid transactions only (`mandatory-`/`block-script-verify-flag-failed`,
    `bad-txns-in-belowout` and the other `bad-txns-*` consensus checks, `TX decode failed`):
    status 2 with `push_err` starting `rejected:`, never sent again. Policy reasons
    (`non-mandatory-`/`mempool-script-verify-flag`, fees, dust, non-final, coinbase maturity)
    stay retryable. Spent coins still mean "done elsewhere".
  - `sendrawtransaction` is called with `maxfeerate = 0`: the node's default cap
    (0.10 BTC/kvB) would otherwise refuse, forever, a will that pays a very high fee.
  - API: `/txlist` returns `rejected`, `/txdetail` returns `retry_next`. Dashboard: REJECTED
    state, "Next attempt" in the detail, legend updated.
- **0.3.2-umbrel.8 — the pusher retries instead of giving up.** A due transaction whose broadcast
  was rejected (e.g. `mempool min fee not met` on a busy network, or the node briefly down) was
  marked failed (status 2) at the first attempt and never sent again. Now, after a rejection, the
  pusher asks the node whether the transaction's coins are still unspent (`gettxout`, mempool
  ignored): if they are, it stays waiting (status 0, reason in `push_err`) and is sent again at
  every block; only spent coins mean "done elsewhere" (status 2). "Already known" answers count as
  sent. A broadcast tx dropped from the mempool with its coins unspent goes back to waiting instead
  of "done elsewhere". On success `push_err` is cleared. Dashboard: new RETRYING state
  (`/api/txlist` returns `retrying`). No schema change. Tested on regtest (Bitcoin Core 32.1).
- **Automatic database backups work again.** The weekly backup lived in `bal-pusher.rs` and was
  lost in the Actix 0.3.2 upgrade (`00c1947`), while the dashboard kept promising it; before that
  it only ran if the pusher happened to start on a Sunday. It now lives in the Umbrel layer
  (`umbrel_api.rs`): a thread checks hourly and creates a backup when the newest is 7 days old,
  so a missed one is caught up. Keeps the newest 12; downloaded backups are never pruned.
- **Manual backup download now includes recent transactions.** It copied `bal.db` alone, leaving
  out whatever was still in `bal.db-wal`. Both backups now use `VACUUM INTO`.

### Changed
- **Versioning scheme clarified**: `<upstream bal-server version>-umbrel.<packaging build>`.
  The first segment always tracks the upstream `bal-server` release this
  codebase is derived from — it only changes when we actually sync/port a
  newer upstream release (see "Upstream sync procedure" in `AGENTS.md`). The
  `-umbrel.N` build number increments for Umbrel-only packaging releases
  (new dashboard features, fixes, branding, etc.) that don't touch the
  upstream lineage. `rust-src/Cargo.toml`, `umbrel-app.yml` and `README.md`
  now all read `0.2.3-umbrel.13` — previously they had drifted into two
  unrelated numbering schemes (`0.2.3-umbrel` in the crate vs. a
  self-invented `0.2.13` counter everywhere else), so the `/version`
  endpoint and the UI badge reported a number that didn't mean anything
  in particular. `0.2.3-umbrel.13` is the 13th Umbrel-packaging build,
  still based on unsynced upstream `0.2.3`.

### Fixed
- **Duplicate version string removed** — `bal-pusher.rs` hard-coded its own
  `VERSION` constant, which could drift from the crate version. It now uses
  `env!("CARGO_PKG_VERSION")`, the same single source of truth as `bal-server.rs`.
  From now on, bumping `rust-src/Cargo.toml` updates both binaries at once.

## [0.2.13] — 2026-07-13

### Added
- **Custom branding** — upload logo image and set logo text via Settings UI,
  visible publicly via `/api/custom-logo` and `/<chain>/info` endpoint.
- `BAL_PUBLIC_URL` env variable — used to build the public `logo_url` in `/info`.
- `.env.example` — sanitized configuration template for public distribution.

### Fixed
- **All Unicode mojibake fixed** — em-dash (—), ellipsis (…), right-arrow (→)
  and emoji corrupted by CP850/CP437 encoding issues are now clean UTF-8
  across every file in the project.
- **Stray `?` before DOCTYPE removed** — caused a stray question mark to appear
  above the logo in the browser.
- **Tor emoji replaced with text** — `🧅` -> `<span class="tor-onion">TOR</span>`
  for reliable cross-platform display.

### Changed
- `umbrel-app.yml` updated with correct em-dash characters in tagline and description.
- Version bumped to 0.2.13 for Umbrel App Store submission.

## [0.2.12] — 2026-07-13

### Added
- Custom logo upload endpoint (`POST /api/upload-logo`, `POST /api/remove-logo`,
  `GET /api/custom-logo`) with magic-bytes validation (PNG/JPEG/WebP/SVG).
- Logo text field in settings with dedicated "Update Logo Text" button.
- `logo_text` and `logo_url` fields in `/<chain>/info` response.
- Client-side validation: format, size ≤200KB, dimensions 32–1024px.
- Branding card in Settings UI with live preview.

### Fixed
- Upload via base64 (pscp) instead of pipe through plink — eliminates Unicode
  corruption during file transfer to Umbrel.

## [0.2.11] — 2026-07-08

### Added
- Logo image upload and branding support (private preview).

## [0.2.10] — 2026-07-01

### Added
- **Backup & Restore** — download full SQLite database via `GET /api/backup`,
  upload and merge backups via `POST /api/merge` (INSERT OR IGNORE — never
  overwrites existing data). Includes nginx config with 500M body size limit.
- **Weekly automatic backups** — every Sunday via `VACUUM INTO`, 12-week retention.
  Runs in bal-pusher, saves to `{db_dir}/backup/bal-YYYYMMDD.db`.
- **Server Description** row in dashboard — third info row below Status,
  loads from `/api/settings`.
- **Network fee per transaction** — displays "—" when unavailable, with
  address decoding fallback for old entries.

### Fixed
- **Cloudflare Tunnel — origin unreachable**: UI container now connected to
  `umbrel_main_network` so cloudflared can resolve `bal-will-ui`.
- **POST /settings on public domain — "Failed to fetch"**: added CORS preflight
  (OPTIONS) handling in nginx settings location, returns 204 with CORS headers.
- **Nginx /api/ prefix stripping broken by double-slash fix**: replaced rewrites
  with `set` + `if` variable construct in settings location.

### Changed
- Container names: `bal-umbrel-*` -> `bal-will-*`
- Image names: `bal-umbrel-rust` -> `bal-will-rust`
- Systemd service: `bal-umbrel.service` -> `bal-will.service`
- App data directory: `app-data/bal-umbrel` -> `app-data/bal-will`
- All documentation rewritten in English
- Clean project structure ready for Umbrel App Store submission

## [0.2.9] — 2026-06-30

### Added
- Umbrel App Store manifest (`umbrel-app.yml`) with icon, category, dependencies
- App icon (`icon.svg`) — Bitcoin orange symbol with lock icon
- Screenshots directory for store gallery images

### Fixed
- ZMQ status not visible in UI due to data directory mismatch
- Settings panel missing after rebuild (outdated index.html on device)

## [0.2.8] — 2026-06-29

### Added
- Server Description field in Settings panel
- Double-slash URL normalization for Electrum plugin compatibility

## [0.2.7] — 2026-06-29

### Fixed
- Regex chain pattern in bal-server.rs — `[^/]?+` captured only 1 character,
  causing 404 on all Electrum requests with chain prefix. Fixed with `[^/]+`
  in an optional nested group.

## [0.2.6] — 2026-06-29

### Added
- Settings Panel in web dashboard (GET/POST /settings)
- Danger confirmation modal for address/fee changes
- `scripts/install-service.sh` — one-command systemd installer

### Fixed
- xpub borrow-after-move in load_settings_file()

### Changed
- Config refactored from `Arc<Mutex<>>` to `Arc<RwLock<>>`

## [0.2.5] — 2026-06-29

### Fixed
- Persistent DB: `APP_DATA_DIR` now defaults to standard Umbrel app-data path
- Auto-start after reboot: added systemd unit with `After=umbrel.service`

## [0.2.4] — 2026-06-28

### Fixed (verified on real Umbrel hardware)
- ZMQ port 28334 (not 28332), env variable properly read
- RPC auth via cookie file (more robust than HTTP-Basic on Umbrel)
- Docker network: pusher joins `umbrel_main_network` to reach Bitcoin Core
- Resilient startup: retry instead of panic
- ZMQ status banner on shared volume
- APP_BITCOIN_* vars explicitly passed into container environment

### Added
- `scripts/configure-umbrel.sh` — auto-detect Bitcoin config
- `.env.example` — configuration template
- FIXES.md — technical bug-fix documentation

## [0.2.3] — 2026-06-25

### Added
- Initial Umbrel OS packaging of bal-server v0.2.3
- Three-container Docker architecture
- Multi-stage Rust build
- Nginx reverse proxy with /api/* routing
- Ed25519 keypair auto-generation on first run
- ZMQ auto-detection and auto-configuration
- Dark web dashboard (vanilla JS, zero external dependencies)
- Tor address display
- tbl_stats creation fix in db.rs
- lib.rs for shared module imports
