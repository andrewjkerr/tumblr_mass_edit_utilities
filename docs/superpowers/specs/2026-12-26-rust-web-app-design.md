# Tumblr Mass Edit Utilities: Rust web app design

Status: draft for approval, 2026-12-26.

## Intent and why

The existing project is a single-user Ruby CLI that mass-edits a Tumblr blog. The owner wants a **website** where other people can log in with their own Tumblr account and run the same kind of job, with **background workers** doing the slow work. The owner also wants to **learn Rust** by building it, so the code should be idiomatic, readable and explained, and each milestone should teach one or two concepts. Clever or heavily abstracted code works against that.

## Goals

- "Log in with Tumblr" (OAuth 2.0) as the only login. Multiple users, each seeing only their own blogs and jobs.
- **PrivatizePosts** as the first and only job: make all published posts on one of the user's blogs private, with optional tag and before-date filters.
- Background workers that survive crashes, resume where they stopped, show progress, and can be cancelled.
- Every Tumblr call counted against one shared, app-wide rate limiter.
- Record the ID of every post a job privatizes, so a later "undo" feature is possible.
- Invite-only access at first (allow-list of Tumblr usernames).
- Runs locally on the owner's tailnet now; can move to a small AWS box later with no code changes.

## Non-goals

- ClearLikes, UpdateCommunityLabels and any other command. ClearLikes is a later milestone. UpdateCommunityLabels is unsupported by the Tumblr API.
- Undo. We log post IDs now; the undo job itself comes later.
- Public sign-up, billing, admin UI, email, mobile apps.
- Credential rotation across multiple API keys (see anti-goals).
- A JavaScript single-page app.

## Anti-goals (a failure even if it "works")

- Reproducing the CLI's rotation through backup API keys. The README already flags it as possibly against Tumblr's terms, and a public site must not do it.
- One user's big job starving everyone else of the shared Tumblr budget.
- Storing Tumblr tokens in plaintext, or logging them.
- Skipping or double-processing posts because of pagination bugs, or touching posts that were not `published` (drafts, queued, already private).
- Accidentally privatizing the wrong blog: a confirmation step is mandatory.

## Constraints

- **Rate limits (verified in Tumblr's docs on 2026-12-26):** per app (consumer key) 1,000 calls/hour and 5,000/day; per IP 300/min. All users share this. A 20,000-post blog takes 4+ days of the whole daily budget. The owner will ask Tumblr for a higher limit before a real launch.
- **OAuth 2.0 (verified):** authorize at `https://www.tumblr.com/oauth2/authorize`, token at `https://api.tumblr.com/v2/oauth2/token`, scopes `basic write offline_access`. Access tokens last about 42 minutes; refresh tokens need `offline_access`.
- **Unverified, must be tested on a throwaway blog before touching real data:**
  - whether Tumblr accepts PKCE;
  - whether refresh tokens rotate (always store the new one either way);
  - whether privatized posts drop out of the post list and shift `page_number` paging;
  - whether legacy `POST /v2/blog/{blog}/post/edit` with `state=private` damages posts written in the newer NPF format (fallback: `PUT /v2/blog/{blog}/posts/{id}`);
  - whether Tumblr's app registration accepts a tailnet HTTPS URL as the redirect URL.
- Hosting now: the owner's machine on a tailnet, reached over HTTPS through `tailscale serve` (session cookies are `Secure`, and Tumblr's redirect needs a URL the browser can reach).
- Hosting later: one small AWS box (EC2/Lightsail) running the same Docker Compose file, with a low monthly cost.
- The existing Ruby CLI stays untouched and keeps working, including its rotation logic. It is a separate tool.

## Approaches considered

**A. Rust web + separate worker process on Postgres, hand-rolled queue (chosen).** One binary with `serve`, `worker` and `migrate` subcommands. Jobs live in a Postgres table and are claimed with `FOR UPDATE SKIP LOCKED`.
- Pros: crash-safe, resumable, teaches SQL, transactions and async; works the same locally and on AWS; web and worker can restart independently.
- Cons: the owner writes a small queue instead of using a library; needs Postgres (a container locally).

**B. Single process, SQLite, jobs as in-process tokio tasks.** Simplest to run.
- Pros: no database server; tiny hosting.
- Cons: a crash loses work unless we still persist job state; the web and worker restart together; migrating to a multi-process setup later means redoing the queue. Kept as the fallback if hosting must be one tiny box.

**C. Queue library (apalis or similar).**
- Pros: less queue code.
- Cons: hides the part the owner wants to learn; the API changes often. Rejected.

A is Opus's recommendation and is this document's proposal; it becomes the choice once the owner approves the document. The owner has confirmed the hosting plan (tailnet now, AWS later), the invite-only launch, PrivatizePosts only for now, and logging changed post IDs.

## Design

### Stack (one choice per need)

| Need | Choice |
|---|---|
| Web framework | axum |
| Pages | askama templates, server-rendered, with htmx for progress polling (no JS build step) |
| Database | Postgres 16 via sqlx (`query!` macros, `sqlx migrate`) |
| HTTP client | reqwest with rustls |
| OAuth | hand-rolled with reqwest (it is two HTTP calls and teaches the most); crates are used for the risky parts: sessions (`tower-sessions`), encryption (`aes-gcm`), secret wrapping (`secrecy`) |
| Rate limiting | `governor` token bucket plus a daily counter in Postgres |
| Errors | `thiserror` for typed errors, `anyhow` in `main` |
| Logging | `tracing`, JSON in production |
| Tests | `#[sqlx::test]`, `wiremock` for a fake Tumblr, axum `oneshot` for handlers |
| Config | environment variables via `dotenvy` into a `Config` struct |

### Login and users

1. The user clicks "Log in with Tumblr". We create a random `state` (and PKCE challenge if Tumblr accepts it), store it in the session, and redirect to Tumblr.
2. On the callback we compare `state` in constant time, exchange the code for tokens, and call `GET /v2/user/info` for the username and blog list.
3. If the username is not in `ALLOWED_TUMBLR_NAMES`, we show "not invited" and store nothing.
4. We upsert the user and their blogs, store the tokens encrypted, and start a new session ID (prevents session fixation).

Sessions: `__Host-session` cookie, `Secure`, `HttpOnly`, `SameSite=Lax` (Lax, not Strict, so the cookie survives the redirect back from Tumblr), 7 days idle expiry, stored in Postgres. Every POST form carries a per-session CSRF token.

Tokens live in `tumblr_connections`, encrypted with AES-256-GCM using a key from `TOKEN_KEY` (with a `key_version` column for future rotation). A token within 5 minutes of expiry is refreshed first, and the new refresh token is always saved. If a refresh fails, the connection is marked `needs_reauth`, that user's jobs pause, and a "Reconnect Tumblr" banner appears.

Logout destroys the session. "Delete my data" cancels the user's jobs and deletes their tokens, jobs, logged post IDs and account row, then links to Tumblr's settings so they can revoke the app there.

Every query touching jobs or blogs filters by the session's user ID. A user can only target blogs listed in their own `/user/info`.

### The PrivatizePosts job

**Starting one:** the user picks one of their blogs, optionally a tag and a before-date. The page shows an estimate (post count from blog info, estimated duration at the current shared budget). They must type the blog name to confirm. The page states that the change cannot be bulk-undone yet. An optional dry run walks the pages without changing anything; it uses budget and the page says so.

**Running:** the worker does one step at a time: fetch one page of posts, privatize the eligible posts, save the cursor and counts, requeue. The ported rules are pure functions with no network or database access:

- only `published` posts are changed; pinned posts are skipped (Tumblr returns the pinned post on every page);
- posts dated on or before 2007-01-01 are skipped;
- stop after 3 pages in a row with no eligible posts;
- stop at a hard cap of 1,000 pages;
- stop when there is no next page.

**Paging risk:** the Ruby code pages with `page_number`, which would skip posts if privatized posts leave the list. Preferred approach: move the `before` timestamp back to the oldest post processed so far. The milestone that ports pagination decides between the two after testing on a throwaway blog.

**Logging for undo:** every privatized post is recorded in `job_changed_items` (job ID, blog, post ID, previous state, timestamp), written in the same transaction as the cursor update so the log and the progress never disagree. A later undo job can re-publish exactly these posts. Re-publishing is safe because only posts that were `published` are ever logged.

**Safe to repeat:** privatizing an already-private post is harmless, so a crash between the Tumblr call and the database write just redoes a page.

### Queue and worker

`jobs` table columns: `id`, `user_id`, `kind`, `params` (JSON), `status`, `cursor` (JSON), progress counts, `attempts`, `run_after`, `last_error`, `heartbeat_at`, timestamps. Statuses: `queued`, `running`, `paused`, `needs_reauth`, `done`, `failed`, `cancelled`.

- A worker claims a job with `UPDATE ... WHERE id = (SELECT ... FOR UPDATE SKIP LOCKED LIMIT 1) RETURNING *`.
- Fairness: among queued jobs, pick the user whose job ran least recently. One active job per user, plus a per-user daily call allowance.
- Crash recovery: a `running` job whose heartbeat is stale goes back to `queued` and resumes from its saved cursor.
- Cancel and pause are checked between steps. The UI polls `/jobs/{id}/progress` through htmx every 3 seconds.
- Errors: 401 triggers one token refresh, then `needs_reauth`. 429 pauses the whole worker until the next window without failing jobs. Other errors retry with exponential backoff and jitter, up to 5 attempts, then `failed`.
- Run exactly one worker process in v1. Single-worker lets the rate limiter live in memory.

### Shared rate limiter

Every Tumblr call goes through one limiter: a token bucket at about 900 calls/hour (headroom under 1,000), plus a Postgres daily counter that stops all work near 4,500 calls/day. This includes login and preview calls from the web process, which record their calls in the same daily counter. Limits are configuration, so they can be raised after Tumblr grants more.

### Security and privacy

Invite-only through `ALLOWED_TUMBLR_NAMES`; request body size limits; rate limits on login routes; `TUMBLR_CLIENT_SECRET`, `TOKEN_KEY` and `SESSION_SECRET` only in environment variables; tokens wrapped in `SecretString` so they cannot be logged by accident. Finished jobs and their changed-post logs are deleted after 90 days (configurable), and connections stuck in `needs_reauth` after 90 days. A privacy page and terms page exist before inviting anyone outside the owner's tailnet (Tumblr's app registration also asks for them).

### Repo layout and CI

A single Cargo crate in `site/` with modules `config`, `db`, `auth`, `tumblr` (client, types, pagination), `jobs` (queue, runner, limiter, kinds) and `web` (routes, templates), plus `migrations/`, `templates/`, a `Dockerfile` and a `docker-compose.yml`. The Ruby code stays at the repo root, and its Sorbet, RSpec and CodeQL workflows stay as they are. Add a `rust.yml` workflow (fmt, clippy with warnings as errors, tests against a Postgres service), add `cargo` to dependabot, and add Rust to CodeQL.

### Local run and later deployment

Local: `docker compose up db`, copy `.env.example` to `.env`, `cargo run -- migrate`, then `cargo run -- serve` and `cargo run -- worker`, and `tailscale serve` for the HTTPS address. A separate development Tumblr app is registered with the tailnet redirect URL. Later: the same Compose file on one small AWS instance, with a multi-stage Dockerfile (`cargo-chef`, committed `.sqlx/` query data, slim runtime image).

## Milestones (each runs and tests on its own)

0. Skeleton: axum `/healthz`, `Config`, tracing. Teaches Cargo, async/tokio, `Result`. Done when `curl /healthz` returns `ok`.
1. Database: Compose Postgres, `migrate` subcommand, users table. Teaches sqlx and clap subcommands. Done when a `#[sqlx::test]` inserts and reads back a user.
2. Pages: askama layout and home page. Teaches traits and templates. Done when the page renders and a handler test passes.
3. Tumblr login: OAuth flow, `/user/info`, user and blog upsert, allow-list. Teaches reqwest, serde, `match` on enums. Done when the owner can log in locally over the tailnet.
4. Sessions, CSRF, logout, encrypted tokens. Teaches tower middleware, extractors, `secrecy`. Done when anonymous users are redirected from the dashboard and tokens in the database are unreadable.
5. Tumblr client port: typed responses, `TumblrError`, token refresh, faked in tests. Teaches thiserror and traits. Done when wiremock tests cover 200, 401 then refresh, and 429.
6. Pagination logic port: pure functions and the RSpec cases ported as unit tests; settle the paging approach on a throwaway blog. Teaches iterators and unit tests. Done when all ported cases pass.
7. Queue and worker: claiming, heartbeat, a no-op job. Teaches transactions, `tokio::select!`, graceful shutdown. Done when killing the worker mid-job and restarting it resumes the job.
8. Global rate limiter and fairness. Teaches `Arc` and shared state. Done when a test shows two users' jobs interleaving and the hourly cap holding.
9. PrivatizePosts end to end: estimate, typed confirmation, progress page, changed-post log. Done when a throwaway blog's posts are all private, with none skipped, verified by count, and every ID is in the log.
10. Cancel, pause, reconnect banner, delete-my-data.
11. Deployment to AWS, CI, privacy and terms pages, a higher rate limit from Tumblr, and inviting more users.

Later, separately: ClearLikes (same machinery; the `after` cursor and ascending-order checks from the Ruby code carry over), undo for PrivatizePosts using the changed-post log.

## Calls made after the builder review (author's decisions, open to the owner's change)

1. **Budget runs out mid-job:** the job goes back to `queued` with `run_after` set to when the budget next has room. It never sits `running` while idle, so a `running` job with a stale heartbeat always means a crash. The progress page says "waiting for API budget, resumes about HH:MM". The daily budget is a rolling 24-hour window counted in Postgres, because Tumblr's exact reset time is not documented.
2. **Splitting the budget:** a fixed per-user daily allowance (config, default 1,500 calls/day) on top of the global budget. Login and preview calls count against the global budget and the user's allowance. No sharing of leftovers in v1.
3. **No reliable paging:** if neither `before` nor `page_number` paging proves reliable on the throwaway blog, the job de-duplicates by post ID (unique `(job_id, post_id)` in `job_changed_items`), re-walks until a full pass finds nothing eligible, and reports any inconsistency instead of claiming success. Milestone 9's "none skipped" check is a second pass that finds zero published eligible posts.
4. **Estimated duration:** based on this job's call count and the current free budget, labelled as an estimate. The web process reads budget state from Postgres only (the worker writes its counts there), so no cross-process memory is needed.
5. **Tailnet redirect rejected by Tumblr:** try, in order: `tailscale funnel` (a public HTTPS address on the owner's tailnet machine), then a real domain pointed at the machine, then a `localhost` redirect for development only.
6. **Allow-list:** an environment variable; a restart to change it is acceptable at this scale. A database table is a later change.
7. **Retention:** finished jobs and their changed-post logs are kept 90 days (config), so undo works within that window. This replaces the 30-day figure in the privacy section.

## Left to the builder

Module and type names, exact schema details, template markup and styling, wording of messages, which crate versions to pin, the exact backoff numbers, the dry-run page layout, and the decision between `page_number` and a moving `before` timestamp once tested.
