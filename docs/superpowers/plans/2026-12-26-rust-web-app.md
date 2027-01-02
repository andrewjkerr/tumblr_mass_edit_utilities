# Rust Web App (PrivatizePosts) Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** A multi-user, invite-only Rust website where people log in with Tumblr and run a background PrivatizePosts job on their own blogs.

**Architecture:** One Cargo crate in `site/` producing one binary with `serve`, `worker` and `migrate` subcommands. axum + askama/htmx serve pages. Postgres holds users, encrypted Tumblr tokens, sessions and a hand-rolled `jobs` queue (claimed with `FOR UPDATE SKIP LOCKED`). One worker process runs jobs one page per step, behind a shared rate limiter.

**Tech Stack:** Rust, axum, askama, htmx, sqlx (Postgres 16), reqwest (rustls), tower-sessions, aes-gcm, secrecy, governor, thiserror/anyhow, tracing, clap, wiremock.

**Spec:** `docs/superpowers/specs/2026-12-26-rust-web-app-design.md`

## Global Constraints

- All work is on branch `rust-web-design` (or a branch cut from it); the Ruby code, its Sorbet/RSpec/CodeQL workflows and `master` are never modified except where a task says "add".
- Commit messages must contain **no** Claude/Anthropic attribution and no `Co-Authored-By` or `Claude-Session` trailer (repo owner's standing rule). Use the configured git identity.
- Tumblr OAuth 2.0: authorize `https://www.tumblr.com/oauth2/authorize` (`client_id`, `response_type=code`, `scope`, `state`, `redirect_uri`); token `https://api.tumblr.com/v2/oauth2/token`; scopes `basic write offline_access`. Tumblr base URLs are configurable so tests can point at wiremock.
- Rate limits: app 1,000 calls/hour and 5,000/day. Configured: hourly token bucket 900/hour (`governor`); rolling-24h daily cap 4,500 (Postgres); per-user daily allowance 1,500 (config). Exactly one worker process.
- Sessions: cookie `__Host-session`, `Secure`, `HttpOnly`, `SameSite=Lax`, 7 days idle, Postgres store. Every POST form carries a per-session CSRF token.
- Tokens: AES-256-GCM, key from `TOKEN_KEY`, `key_version` column; refresh when within 5 minutes of expiry; always store the returned refresh token. Wrap secrets in `secrecy::SecretString`; never log tokens.
- Env vars: `DATABASE_URL`, `BASE_URL`, `BIND_ADDR`, `TUMBLR_CLIENT_ID`, `TUMBLR_CLIENT_SECRET`, `TOKEN_KEY`, `SESSION_SECRET`, `ALLOWED_TUMBLR_NAMES` (comma-separated, case-insensitive).
- Job statuses: `queued | running | paused | needs_reauth | done | failed | cancelled`. One active job per user. Budget exhaustion sets the job back to `queued` with `run_after`; never idle in `running`. Retries: exponential backoff with jitter, 5 attempts, then `failed`.
- PrivatizePosts rules: only `published` posts change; skip pinned; skip posts dated on or before 2007-01-01; stop after 3 consecutive pages with no eligible posts; hard cap 1,000 pages; stop when no next page. Every privatized post is written to `job_changed_items` (unique `(job_id, post_id)`) in the same transaction as the cursor update.
- Retention: finished jobs and their logs 90 days (config); `needs_reauth` connections 90 days.
- Postgres 16; Rust stable; `cargo clippy -- -D warnings` and `cargo fmt --check` must pass on every task.
- Code is written for a Rust learner: plain, idiomatic, commented where a Rust concept is being used for the first time; no macros or abstractions beyond those named here.

## Review Focus

1. A post whose `state` is `draft`, `queue`, or any unknown string appears in a page: it is skipped, never causes a decode failure, and is never logged as changed.
2. A user submits a blog name or job ID that belongs to someone else (edited form, guessed URL): 404, nothing created or changed.
3. Double-submit or two tabs confirming the same job: exactly one active job exists (partial unique index), the second request shows the existing job.
4. The web process and the worker refresh the same user's token at the same moment while Tumblr rotates refresh tokens: only one refresh happens and the stored token stays valid.
5. Tumblr answers with a non-JSON body (e.g. an HTML 502 page) or a 200 with unexpected shape: a retryable `TumblrError`, no panic, no job marked `failed` on the first occurrence.

---

## File Structure (`site/`)

```
Cargo.toml, rust-toolchain.toml, .env.example, docker-compose.yml, Dockerfile
migrations/0001_users.sql 0002_sessions.sql 0003_connections.sql 0004_jobs.sql 0005_api_calls.sql
templates/base.html home.html dashboard.html job.html privacy.html terms.html
src/main.rs            clap subcommands, wiring only
src/config.rs          Config::from_env
src/db.rs              connect, migrate, small query modules (users.rs, connections.rs, jobs.rs, changed_items.rs, api_calls.rs under src/db/)
src/crypto.rs          encrypt/decrypt tokens
src/auth/              session.rs (layer, csrf, extractors), login.rs (routes), allowlist.rs
src/tumblr/            oauth.rs, client.rs (TumblrApi trait + HttpTumblr), types.rs, error.rs, pagination.rs
src/jobs/              queue.rs, runner.rs, privatize.rs, limiter.rs, cleanup.rs
src/web/               mod.rs (router, AppState), pages.rs, jobs_routes.rs, account.rs
tests/                 integration tests (one file per area)
examples/probe_paging.rs   manual probe against a throwaway blog
```

---

### Task 0: Skeleton

*Teaches: Cargo, async/tokio, `Result`, clap subcommands.*

**Files:** Create `site/Cargo.toml`, `site/rust-toolchain.toml`, `site/src/main.rs`, `site/src/config.rs`, `site/src/web/mod.rs`, `site/.env.example`; Test `site/tests/health.rs`, unit tests in `config.rs`.

**Interfaces:**
- Produces: `Config { database_url: String, bind_addr: SocketAddr, base_url: Url, tumblr_client_id: String, tumblr_client_secret: SecretString, token_key: [u8; 32], session_secret: SecretString, allowed_tumblr_names: HashSet<String> }`; `Config::from_env() -> Result<Config, ConfigError>`; `Config::from_map(&HashMap<String,String>) -> Result<Config, ConfigError>` (for tests); `AppState { config: Arc<Config> }` (grows in later tasks); `web::router(state: AppState) -> axum::Router`.

- [ ] **Step 1: Write failing tests.** `tests/health.rs`: `healthz_returns_ok` — `router(test_state()).oneshot(GET /healthz)` → status 200, body `ok`. In `config.rs`: `from_map_parses_allowlist_lowercased` ("Alice, bob" → {"alice","bob"}); `from_map_errors_when_token_key_missing`; `from_map_errors_when_token_key_not_32_bytes` (base64-encoded key).
- [ ] **Step 2: Run** `cargo test` in `site/`; expect compile/test failures.
- [ ] **Step 3: Implement** the signatures above. `TOKEN_KEY` is base64 of 32 bytes. `main.rs`: `#[tokio::main]`, clap enum `Command { Serve, Worker, Migrate }` where `Worker`/`Migrate` print "not implemented yet"; `tracing_subscriber` init (JSON when `APP_ENV=production`).
- [ ] **Step 4: Run** `cargo test && cargo clippy -- -D warnings && cargo fmt --check`; expect pass. Manual: `cargo run -- serve`, `curl localhost:3000/healthz` prints `ok`.
- [ ] **Step 5: Commit** `git add site && git commit -m "Add Rust site skeleton with healthz and config"`

### Task 1: Database and users

*Teaches: sqlx, `query!`, migrations, `#[sqlx::test]`.*

**Files:** Create `site/docker-compose.yml` (Postgres 16 on 5432, volume), `site/migrations/0001_users.sql`, `site/src/db.rs`, `site/src/db/users.rs`; Modify `main.rs` (`migrate` subcommand), `AppState` (add `pool: PgPool`); commit `site/.sqlx/` (offline query data, via `cargo sqlx prepare`).

**Interfaces:**
- Produces: tables `users(id uuid pk, tumblr_name text unique not null, created_at)` and `blogs(id, user_id fk on delete cascade, name text, url text, is_primary bool, unique(user_id,name))`; `db::connect(url: &str) -> Result<PgPool>`; `db::migrate(&PgPool) -> Result<()>`; `users::upsert_with_blogs(pool: &PgPool, name: &str, blogs: &[BlogInfo]) -> Result<User>`; `users::find(pool, id: Uuid) -> Result<Option<User>>`; `users::blogs_for(pool, user_id: Uuid) -> Result<Vec<Blog>>`; `BlogInfo { name: String, url: String, primary: bool }` (defined in `tumblr/types.rs`, minimal now).

- [ ] **Step 1: Write failing tests** (`#[sqlx::test]`): `upsert_creates_user_and_blogs`; `upsert_twice_does_not_duplicate_user` (same name, one row, blogs replaced by the second call's list); `blogs_for_other_user_is_empty`.
- [ ] **Step 2: Run** `docker compose up -d db && cargo test`; expect failures.
- [ ] **Step 3: Implement** the migration and functions; `Migrate` subcommand runs `db::migrate`.
- [ ] **Step 4: Run** tests; expect pass. Manual: `cargo run -- migrate` succeeds twice in a row.
- [ ] **Step 5: Commit** `git add site && git commit -m "Add Postgres, migrations and users"`

### Task 2: Pages

*Teaches: traits, askama templates.*

**Files:** Create `site/templates/base.html`, `home.html`, `site/src/web/pages.rs`; Test `site/tests/pages.rs`.

**Interfaces:**
- Produces: `GET /` rendering the home page with a "Log in with Tumblr" link to `/auth/login`; `base.html` layout with blocks `title` and `content`, htmx script tag, and a slot for a flash/banner message.

- [ ] **Step 1: Write failing test** `home_page_has_login_link`: GET `/` → 200, HTML contains `href="/auth/login"` and the text `Log in with Tumblr`.
- [ ] **Step 2: Run** `cargo test --test pages`; expect fail.
- [ ] **Step 3: Implement** `pages::home() -> impl IntoResponse` with a `#[derive(Template)] HomeTemplate`; register route.
- [ ] **Step 4: Run** tests; expect pass.
- [ ] **Step 5: Commit** `git add site && git commit -m "Add layout and home page"`

### Task 3: Sessions, CSRF, logout

*Teaches: tower middleware, extractors, ownership of request data.*

**Files:** Create `site/migrations/0002_sessions.sql` (tower-sessions store table, as required by the store crate), `site/src/auth/session.rs`; Modify `web/mod.rs`, `Cargo.toml`; Test `site/tests/sessions.rs`.

**Interfaces:**
- Produces: `session::layer(pool: &PgPool, secret: &SecretString) -> SessionManagerLayer<PostgresStore>` configured per Global Constraints; `CurrentUser { id: Uuid, tumblr_name: String }` axum extractor (`FromRequestParts<AppState>`) that redirects anonymous requests to `/` (303); `session::login(session: &Session, user_id: Uuid)` (cycles the session ID, sets user); `csrf::token(session: &Session) -> String` (creates once per session); `Csrf` extractor/guard `verify(session, submitted: &str) -> Result<(), StatusCode>` (constant-time compare, 403 on mismatch); `POST /auth/logout` (CSRF-checked, destroys session, redirects `/`); `GET /dashboard` (placeholder showing the user's name, requires `CurrentUser`).

- [ ] **Step 1: Write failing tests:** `dashboard_redirects_anonymous_to_home` (303, `Location: /`); `session_cookie_is_host_prefixed_secure_httponly_lax`; `login_cycles_session_id` (id before ≠ id after); `logout_without_csrf_is_403`; `logout_with_csrf_clears_session`.
- [ ] **Step 2: Run** `cargo test --test sessions`; expect fail.
- [ ] **Step 3: Implement** per signatures; use a test-only route to log in (`#[cfg(test)]`) for the tests.
- [ ] **Step 4: Run** tests and the Task 0 gates; expect pass.
- [ ] **Step 5: Commit** `git add site && git commit -m "Add sessions, CSRF and logout"`

### Task 4: Token encryption and connection storage

*Teaches: `Result` and error enums, byte slices, `secrecy`, row locking.*

**Files:** Create `site/src/crypto.rs`, `site/migrations/0003_connections.sql`, `site/src/db/connections.rs`; Test unit tests in `crypto.rs`, `#[sqlx::test]` in `db/connections.rs`.

**Interfaces:**
- Produces: `crypto::encrypt(key: &[u8;32], plaintext: &str) -> Vec<u8>` (random 12-byte nonce prepended); `crypto::decrypt(key: &[u8;32], blob: &[u8]) -> Result<SecretString, CryptoError>`. Table `tumblr_connections(user_id pk fk, access_token_enc bytea, refresh_token_enc bytea, expires_at timestamptz, key_version int, needs_reauth bool default false, updated_at)`. `connections::save(pool, key, user_id, &TokenSet) -> Result<()>`; `connections::load(pool, key, user_id) -> Result<Option<StoredConnection>>` where `StoredConnection { access_token: SecretString, refresh_token: SecretString, expires_at: DateTime<Utc>, needs_reauth: bool }`; `connections::with_refresh_lock<F>(pool, user_id, f)` — runs `f` inside a transaction holding `SELECT ... FOR UPDATE` on the user's connection row; `connections::mark_needs_reauth(pool, user_id) -> Result<()>`. `TokenSet { access_token: SecretString, refresh_token: Option<SecretString>, expires_in_secs: i64 }` (in `tumblr/types.rs`).

- [ ] **Step 1: Write failing tests:** `encrypt_then_decrypt_roundtrips`; `decrypt_with_wrong_key_fails`; `encrypting_twice_gives_different_blobs`; `tampered_blob_fails_to_decrypt`; `saved_tokens_are_not_plaintext_in_db` (query raw column, assert it does not contain the token string); `load_returns_saved_tokens`; `refresh_lock_serialises_two_callers` (two tasks both call `with_refresh_lock`; the second sees the first's committed write).
- [ ] **Step 2: Run** `cargo test`; expect fail.
- [ ] **Step 3: Implement** with `aes-gcm`; `save` keeps the old refresh token when `TokenSet.refresh_token` is `None`.
- [ ] **Step 4: Run** tests and gates; expect pass.
- [ ] **Step 5: Commit** `git add site && git commit -m "Add token encryption and connection storage"`

### Task 5: Tumblr login

*Teaches: reqwest, serde, `match` on enums.*

**Files:** Create `site/src/tumblr/oauth.rs`, `site/src/tumblr/types.rs` (extend), `site/src/auth/login.rs`, `site/src/auth/allowlist.rs`; Modify `Config` (add `tumblr_authorize_url`, `tumblr_api_base` with the documented defaults); Test `site/tests/login.rs` (wiremock).

**Interfaces:**
- Consumes: Task 3 `session::login`, Task 4 `connections::save`, Task 1 `users::upsert_with_blogs`.
- Produces: `oauth::authorize_url(cfg: &Config, state: &str, pkce_challenge: Option<&str>) -> Url`; `oauth::exchange_code(http: &reqwest::Client, cfg: &Config, code: &str, pkce_verifier: Option<&str>) -> Result<TokenSet, TumblrError>`; `oauth::refresh(http, cfg, refresh_token: &SecretString) -> Result<TokenSet, TumblrError>`; `tumblr::client::fetch_user_info(http, cfg, access_token: &SecretString) -> Result<UserInfo, TumblrError>` with `UserInfo { name: String, blogs: Vec<BlogInfo> }`; `allowlist::is_allowed(cfg: &Config, name: &str) -> bool`; routes `GET /auth/login` and `GET /auth/callback`; `TumblrError` enum (`Unauthorized`, `RateLimited`, `Api{status:u16,message:String}`, `Network(reqwest::Error)`, `Decode(String)`) in `tumblr/error.rs`.

- [ ] **Step 1: Write failing tests:** `login_redirects_to_tumblr_with_state_and_scopes` (Location has `client_id`, `scope=basic write offline_access`, `state` equal to the one stored in the session); `callback_with_wrong_state_is_400_and_creates_nothing`; `callback_with_allowed_user_creates_user_blogs_and_encrypted_connection_and_logs_in`; `callback_with_user_not_on_allowlist_shows_not_invited_and_stores_nothing`; `allowlist_is_case_insensitive`; `exchange_code_sends_form_with_grant_type_authorization_code`; `callback_when_token_exchange_fails_shows_error_page` (wiremock 400).
- [ ] **Step 2: Run** `cargo test --test login`; expect fail.
- [ ] **Step 3: Implement** the signatures. The state value is 32 random bytes, base64url, stored in the session; compared in constant time. Send a PKCE S256 challenge behind a `Config.use_pkce: bool` (default true).
- [ ] **Step 4: Run** tests and gates; expect pass.
- [ ] **Step 5: Manual verification with a real Tumblr app** (development app, redirect = the `tailscale serve` HTTPS URL): log in as the owner. Record in `site/docs/tumblr-api-notes.md` (create): whether PKCE was accepted, whether the tailnet URL was accepted as redirect (else use the fallback order in the spec), and whether the refresh response contains a new refresh token. If PKCE is rejected set the default to false.
- [ ] **Step 6: Commit** `git add site && git commit -m "Add Tumblr OAuth login with allow-list"`

### Task 6: Tumblr API client

*Teaches: traits, generics, thiserror, retries.*

**Files:** Create/extend `site/src/tumblr/client.rs`, `types.rs`, `error.rs`; Test `site/tests/tumblr_client.rs` (wiremock).

**Interfaces:**
- Consumes: Task 4 `with_refresh_lock`, Task 5 `oauth::refresh`.
- Produces: `type UserId = uuid::Uuid;` (in `tumblr/types.rs`); `trait TumblrApi { async fn user_info(&self, user: UserId) -> Result<UserInfo, TumblrError>; async fn posts(&self, user: UserId, blog: &str, q: &PostsQuery) -> Result<PostsPage, TumblrError>; async fn make_private(&self, user: UserId, blog: &str, post_id: &str) -> Result<(), TumblrError>; }` implemented by `HttpTumblr { http, cfg, pool, key }`; `PostsQuery { before: Option<i64>, page_number: Option<String>, tag: Option<String>, limit: u32 }` (limit default 50, from `POST_GET_LIMIT`); `PostsPage { posts: Vec<Post>, next_page_number: Option<String> }`; `Post { id: String, post_url: String, reblog_key: String, state: PostState, is_pinned: bool, date: String }`; `enum PostState { Published, Private, #[serde(other)] Other }`; `HttpTumblr::access_token(&self, user) -> Result<SecretString, TumblrError>` (refreshes under `with_refresh_lock` when expiry is within 5 minutes, re-reading after taking the lock so a concurrent refresh is not repeated; on refresh failure calls `mark_needs_reauth` and returns `Unauthorized`).

- [ ] **Step 1: Write failing tests:** `posts_decodes_a_page_and_next_page_number`; `unknown_post_state_decodes_as_other` (Review Focus 1); `status_429_limit_exceeded_is_rate_limited`; `status_401_refreshes_once_and_retries_then_succeeds`; `status_401_after_refresh_marks_needs_reauth`; `html_502_body_is_decode_or_api_error_not_panic` (Review Focus 5); `token_near_expiry_is_refreshed_before_call`; `concurrent_calls_refresh_only_once` (Review Focus 4; two concurrent calls, wiremock expects exactly 1 token request); `make_private_posts_state_private_form` (asserts form `state=private`).
- [ ] **Step 2: Run** `cargo test --test tumblr_client`; expect fail.
- [ ] **Step 3: Implement.** Legacy edit endpoint `POST /v2/blog/{blog}/post/edit` with `id` and `state=private`; keep it behind a `make_private` method so it can be swapped for the NPF `PUT /v2/blog/{blog}/posts/{id}` if Task 7's probe shows damage. Use `async fn` in the trait with generics (no `dyn`).
- [ ] **Step 4: Run** tests and gates; expect pass.
- [ ] **Step 5: Commit** `git add site && git commit -m "Add typed Tumblr API client with token refresh"`

### Task 7: Pagination logic and API probe

*Teaches: iterators, enums, pure functions, unit tests.*

**Files:** Create `site/src/tumblr/pagination.rs`, `site/examples/probe_paging.rs`; extend `site/docs/tumblr-api-notes.md`.

**Interfaces:**
- Consumes: Task 6 `Post`, `PostsPage`, `PostsQuery`, `PostState`.
- Produces: consts `MAX_CONSECUTIVE_EMPTY_PAGES = 3`, `MAX_PAGES = 1000`, `CUTOFF_DATE = 2007-01-01`; `should_skip_post(post: &Post) -> bool` (pinned, or date on or before cutoff; parses Tumblr's `"2020-01-01 12:00:00 GMT"` format; an unparseable date skips the post); `eligible(post: &Post) -> bool` (`Published` and not skipped); `enum Cursor { PageNumber(Option<String>), Before(Option<i64>) }`; `PagingState { cursor: Cursor, pages_seen: u32, consecutive_empty: u32 }` (serde, stored in `jobs.cursor`); `enum PageDecision { Process { post_ids: Vec<String>, next: PagingState }, Stop(StopReason) }`; `enum StopReason { NoPosts, NoNextPage, EmptyPagesInARow, MaxPages }`; `next_decision(state: &PagingState, page: &PostsPage) -> PageDecision`.

- [ ] **Step 1: Run the probe first.** Write `examples/probe_paging.rs` (takes a blog name and a user ID of the logged-in developer; uses `HttpTumblr`). On a **throwaway blog** with ~120 posts, it privatizes in batches of 10 and prints, after each batch, whether the next page repeats, skips, or shifts posts under `page_number` vs a moving `before` timestamp; also edits one NPF-format post and prints before/after to detect formatting damage. Record the findings and the chosen `Cursor` variant in `tumblr-api-notes.md`. (This step touches only the throwaway blog and needs the owner to confirm the blog name before running.)
- [ ] **Step 2: Write failing tests** (port of `spec/command/base/iterate_through_posts_spec.rb`): `eligible_true_for_normal_published_post`; `eligible_false_for_private_post`; `eligible_false_for_other_state`; `should_skip_true_for_pinned`; `should_skip_true_for_date_on_2007_01_01`; `should_skip_true_for_date_before_2007`; `should_skip_false_for_date_after_2007`; `should_skip_true_for_unparseable_date`; `decision_stops_with_no_posts_on_empty_page`; `decision_processes_only_eligible_posts`; `decision_stops_no_next_page_after_processing_last_page`; `decision_follows_next_page_number`; `three_pages_of_only_pinned_posts_stops_with_empty_pages_in_a_row`; `empty_count_resets_after_a_page_with_eligible_posts`; `stops_at_max_pages`; `empty_blog_stops_immediately_with_no_ids`.
- [ ] **Step 3: Run** `cargo test pagination`; expect fail.
- [ ] **Step 4: Implement** the signatures; no network or database access in this module.
- [ ] **Step 5: Run** tests and gates; expect pass.
- [ ] **Step 6: Commit** `git add site && git commit -m "Port pagination rules and record Tumblr paging behaviour"`

### Task 8: Job queue and worker

*Teaches: transactions, `tokio::select!`, graceful shutdown.*

**Files:** Create `site/migrations/0004_jobs.sql`, `site/src/db/jobs.rs`, `site/src/db/changed_items.rs`, `site/src/jobs/queue.rs`, `site/src/jobs/runner.rs`; Modify `main.rs` (`worker` subcommand); Test `#[sqlx::test]` in `tests/queue.rs`.

**Interfaces:**
- Produces: tables `jobs(id uuid pk, user_id fk, kind text, params jsonb, status text, cursor jsonb, progress jsonb, attempts int, run_after timestamptz, last_error text, heartbeat_at timestamptz, created_at, finished_at)` with a **partial unique index** on `(user_id)` where status in (`queued`,`running`,`paused`,`needs_reauth`); `job_changed_items(job_id fk on delete cascade, blog text, post_id text, previous_state text, changed_at, unique(job_id, post_id))`. `queue::enqueue(pool, user_id, kind: JobKind, params: serde_json::Value) -> Result<EnqueueResult>` where `EnqueueResult::{Created(Job), AlreadyActive(Job)}`; `queue::claim_next(pool) -> Result<Option<Job>>` (picks the queued job with `run_after <= now()` whose user ran least recently; `FOR UPDATE SKIP LOCKED`; sets `running`, `heartbeat_at`); `queue::heartbeat(pool, job_id)`; `queue::requeue_stale(pool, older_than: Duration) -> Result<u64>`; `queue::finish(pool, job_id, status, last_error: Option<&str>)`; `queue::save_step(tx, job_id, cursor, progress)`; `trait JobKindRunner { async fn run_step(&self, job: &Job) -> Result<StepOutcome> }` with `enum StepOutcome { Continue, Done, WaitUntil(DateTime<Utc>), NeedsReauth, Retry(String) }`; `runner::run_forever(pool, runner, shutdown: CancellationToken)` loop.

- [ ] **Step 1: Write failing tests:** `claim_next_returns_none_when_empty`; `two_workers_never_claim_the_same_job`; `claim_skips_jobs_with_future_run_after`; `claim_prefers_user_who_ran_least_recently`; `second_enqueue_for_same_user_returns_already_active` (Review Focus 3); `requeue_stale_resets_running_job_with_old_heartbeat`; `retry_backs_off_and_fails_after_five_attempts`; `cancel_flag_stops_job_between_steps`; `worker_resumes_from_saved_cursor_after_restart` (run two steps with a fake runner, drop the worker, start a new one, assert it continues from the saved cursor).
- [ ] **Step 2: Run** `cargo test --test queue`; expect fail.
- [ ] **Step 3: Implement.** The runner executes `run_step` in a loop, heartbeats every 15 s, and on SIGINT/SIGTERM finishes the current step then exits. Backoff: `min(2^attempts * 5s, 15min)` plus up to 20% jitter.
- [ ] **Step 4: Run** tests and gates; expect pass. Manual: start the worker with a no-op `JobKindRunner` that takes 5 s per step, kill it mid-job, restart it, and watch the job resume.
- [ ] **Step 5: Commit** `git add site && git commit -m "Add Postgres-backed job queue and worker loop"`

### Task 9: Shared rate limiter and fairness

*Teaches: `Arc`, shared state, async locking.*

**Files:** Create `site/migrations/0005_api_calls.sql`, `site/src/db/api_calls.rs`, `site/src/jobs/limiter.rs`; Modify `HttpTumblr` construction so every request passes through the limiter; Test `tests/limiter.rs`.

**Interfaces:**
- Produces: table `api_calls(id bigserial, user_id uuid, at timestamptz default now())` indexed on `at`; `Limits { hourly: u32, daily: u32, per_user_daily: u32 }` (defaults 900 / 4500 / 1500, config-overridable); `trait Budget { async fn acquire(&self, user: UserId) -> Result<(), BudgetWait> }` with `struct BudgetWait { retry_at: DateTime<Utc>, reason: WaitReason }` and `enum WaitReason { Hourly, Daily, UserAllowance }`; `WorkerBudget` (governor bucket + Postgres rolling-24h counts; every acquire inserts an `api_calls` row); `RecordOnlyBudget` for the web process (inserts the row, never blocks); `HttpTumblr` gains a `budget: Arc<dyn Budget>`-style field (use a generic parameter or enum; the plan does not require `dyn`). A 429 from Tumblr sets a worker-wide `paused_until` for the next hour.

- [ ] **Step 1: Write failing tests** (fake clock where needed): `hourly_cap_blocks_901st_call_with_retry_at_in_the_future`; `daily_cap_counts_rolling_24h_not_calendar_day`; `per_user_allowance_blocks_only_that_user`; `web_calls_count_toward_daily_total`; `two_users_jobs_interleave_when_budget_is_shared` (two queued users, five steps, alternating user IDs); `budget_wait_requeues_job_with_run_after_instead_of_running` (job status `queued`, `run_after = retry_at`).
- [ ] **Step 2: Run** `cargo test --test limiter`; expect fail.
- [ ] **Step 3: Implement** with `governor` for the hourly bucket and SQL counts for the rolling windows.
- [ ] **Step 4: Run** tests and gates; expect pass.
- [ ] **Step 5: Commit** `git add site && git commit -m "Add shared Tumblr rate limiter and fair scheduling"`

### Task 10: PrivatizePosts end to end

*Teaches: forms, htmx polling, composing everything.*

**Files:** Create `site/src/jobs/privatize.rs`, `site/src/web/jobs_routes.rs`, `site/templates/dashboard.html` (extend), `job.html`; Test `tests/privatize.rs`, `tests/jobs_routes.rs`.

**Interfaces:**
- Consumes: Tasks 6-9.
- Produces: `PrivatizeParams { blog: String, tag: Option<String>, before: Option<i64>, dry_run: bool }`; `PrivatizeRunner<A: TumblrApi>` implementing `JobKindRunner` (one step = fetch a page via `posts`, `next_decision`, privatize each eligible id with `make_private`, then in one transaction insert the `job_changed_items` rows and `save_step` the new `PagingState` and counts; dry runs skip `make_private` and the log; maps `TumblrError::RateLimited` → `WaitUntil`, `Unauthorized` → `NeedsReauth`, others → `Retry`; `Done` when `next_decision` returns `Stop`); routes `GET /blogs/{name}/privatize` (estimate page: post count, estimated duration from this job's call count and the free budget, labelled an estimate, with the not-undoable warning), `POST /jobs` (CSRF; requires the typed blog name to equal the chosen blog; blog must be in `blogs_for(current_user)`), `GET /jobs/{id}` and `GET /jobs/{id}/progress` (htmx fragment polled every 3 s; shows "waiting for API budget, resumes about HH:MM" when `queued` with `run_after`), both scoped to the current user.

- [ ] **Step 1: Write failing tests:** `step_privatizes_eligible_posts_and_logs_each_id`; `step_skips_draft_queue_and_unknown_states_and_never_logs_them` (Review Focus 1); `log_and_cursor_are_committed_together` (force a failure after `make_private` but before commit; neither the log nor the cursor advance, and re-running the step is safe); `dry_run_calls_no_edit_endpoint_and_logs_nothing`; `empty_blog_finishes_done_with_zero_changed`; `unauthorized_sets_job_needs_reauth`; `rate_limited_requeues_with_run_after`; `create_job_requires_typed_blog_name_to_match`; `create_job_for_blog_not_owned_is_404` (Review Focus 2); `view_other_users_job_is_404` (Review Focus 2); `double_post_creates_one_job` (Review Focus 3); `post_without_csrf_is_403`; `progress_fragment_shows_waiting_message_when_budget_exhausted`; `full_flow_with_wiremock_privatizes_three_pages_then_done` (3 pages × 2 eligible posts + pinned post each page; ends `done`, 6 changed items, 6 edit calls).
- [ ] **Step 2: Run** `cargo test --test privatize --test jobs_routes`; expect fail.
- [ ] **Step 3: Implement** per the signatures; wire `PrivatizeRunner` into the `worker` subcommand.
- [ ] **Step 4: Run** tests and gates; expect pass.
- [ ] **Step 5: Manual verification on the throwaway blog:** log in, start a job, confirm all posts become private, none skipped (second dry run reports zero eligible posts), and every ID is in `job_changed_items`. Never run against a real blog.
- [ ] **Step 6: Commit** `git add site && git commit -m "Add PrivatizePosts job, routes and progress page"`

### Task 11: Cancel, pause, reconnect banner, delete my data

**Files:** Create `site/src/web/account.rs`; Modify `jobs_routes.rs`, `base.html`; Test `tests/account.rs`.

**Interfaces:**
- Produces: `POST /jobs/{id}/cancel` and `POST /jobs/{id}/pause` and `POST /jobs/{id}/resume` (CSRF, owner-only); `base.html` shows a "Reconnect Tumblr" banner linking to `/auth/login` when the user's connection `needs_reauth`; re-login clears `needs_reauth` and moves `needs_reauth` jobs back to `queued`; `POST /account/delete` (CSRF, typed confirmation of the Tumblr username) cancels active jobs, deletes the user row (cascades to blogs, connection, jobs, changed items), destroys the session, and shows a page linking to Tumblr's connected-apps settings.

- [ ] **Step 1: Write failing tests:** `cancel_stops_running_job_before_next_step`; `pause_then_resume_continues_from_cursor`; `other_users_job_cannot_be_cancelled` (404); `needs_reauth_shows_banner`; `relogin_requeues_needs_reauth_jobs`; `delete_account_removes_all_user_rows`; `delete_account_requires_typed_username`.
- [ ] **Step 2: Run** `cargo test --test account`; expect fail.
- [ ] **Step 3: Implement** per the signatures.
- [ ] **Step 4: Run** tests and gates; expect pass.
- [ ] **Step 5: Commit** `git add site && git commit -m "Add job controls, reconnect banner and account deletion"`

### Task 12: Retention, legal pages, CI, deployment

**Files:** Create `site/src/jobs/cleanup.rs`, `site/templates/privacy.html`, `terms.html`, `site/Dockerfile`, `.github/workflows/rust.yml`; Modify `docker-compose.yml` (add `web` and `worker` services using the same image), `.github/dependabot.yml` (add `cargo`, directory `/site`), `.github/workflows/codeql.yml` (add `rust` to the language matrix), `README.md` (add a "Rust web app" section; do not alter the Ruby CLI instructions); Test `tests/cleanup.rs`.

**Interfaces:**
- Produces: `cleanup::run_once(pool, retention: Duration) -> Result<CleanupReport>` deleting finished jobs (and cascaded changed items) older than 90 days and connections with `needs_reauth` older than 90 days, scheduled hourly inside the worker; `GET /privacy` and `GET /terms` (public, linked from the footer); `Dockerfile` multi-stage (`rust:1-bookworm` with `cargo-chef`, `SQLX_OFFLINE=true`, runtime `debian:bookworm-slim` with CA certificates, binary, templates, migrations); `rust.yml` runs `cargo fmt --check`, `cargo clippy -- -D warnings`, `cargo test` with a Postgres 16 service, on push to `master` and on pull requests touching `site/`.

- Also produces (request hardening, in `web/mod.rs`): a request body size limit of 64 KiB on all routes (`413` above it) and a per-IP rate limit of 10 requests/minute on `/auth/login` and `/auth/callback` (`429` above it).

- [ ] **Step 1: Write failing tests:** `cleanup_deletes_old_finished_jobs_and_their_changed_items`; `cleanup_keeps_active_and_recent_jobs`; `cleanup_deletes_stale_needs_reauth_connections`; `privacy_and_terms_pages_are_public`; `oversized_body_is_413`; `eleventh_login_request_in_a_minute_is_429`.
- [ ] **Step 2: Run** `cargo test --test cleanup`; expect fail.
- [ ] **Step 3: Implement** per the signatures. The privacy page states what is stored (Tumblr username, blogs, encrypted tokens, job logs of changed post IDs), retention (90 days), and how to delete everything.
- [ ] **Step 4: Run** `cargo test` and gates; `docker compose build` and `docker compose up` bring up db, web and worker; `curl /healthz` works through them.
- [ ] **Step 5: Commit** `git add site .github README.md && git commit -m "Add retention cleanup, legal pages, CI and Docker deployment"`
- [ ] **Step 6: Deployment checklist (manual, owner-run):** copy the Compose setup to the AWS instance, set the env vars, register the production Tumblr app's redirect URL, request a higher rate limit from Tumblr, add invitees to `ALLOWED_TUMBLR_NAMES`.
