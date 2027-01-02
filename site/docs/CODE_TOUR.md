# A tour of the code (for someone learning Rust)

This walks through `site/` from the outside in: what runs, how a request travels, how a
background job runs, and where the interesting Rust ideas show up. Every file path is real, so
open them alongside. Line numbers drift; search for the names in **bold**.

## 1. The big picture

One program, three modes (`src/main.rs`):

```
tumblr_site serve     the website (axum)      -> talks to Postgres, Tumblr (login only)
tumblr_site worker    the background worker   -> talks to Postgres and Tumblr
tumblr_site migrate   apply SQL migrations    -> talks to Postgres, then exits
```

The web process and the worker never talk to each other directly. **Postgres is the meeting
point**: the website writes a row into the `jobs` table ("please privatize this blog"); the
worker polls that table, does a bit of work, and writes progress back; the website's progress
page reads it. That is the whole architecture.

```
browser ──► serve ──► Postgres ◄── worker ──► Tumblr API
              ▲                       │
              └──── progress page ◄───┘ (reads the jobs row)
```

## 2. Folder map

```
src/
  main.rs        the three modes, signal handling, logging setup
  lib.rs         lists the modules; main.rs is a thin wrapper (see "Rust idea: lib + bin")
  config.rs      reads environment variables into a typed Config
  crypto.rs      AES-GCM encrypt/decrypt for Tumblr tokens
  db.rs, db/     connect + migrate, then one file of SQL queries per table
  auth/          login (OAuth), sessions, CSRF tokens, the invite allowlist
  tumblr/        everything about talking to Tumblr
  jobs/          queue, worker loop, budget limiter, the PrivatizePosts job
  web/           routes (handlers) for pages, jobs, account deletion, rate limits
templates/       HTML (askama templates), htmx for live progress
migrations/      numbered .sql files that build the schema
tests/           integration tests (each file is its own test program)
```

A good rule for reading it: **`web/` and `jobs/` are the "what happens" layers; `db/` and
`tumblr/` are the "talk to the outside world" layers.** Handlers call `db/` functions; they do
not contain SQL themselves.

## 3. Reading order that works

1. `src/main.rs` (127 lines): the three entry points.
2. `src/web/mod.rs`: the router; every URL in the app is one line here.
3. `src/web/jobs_routes.rs` -> `create`: a full handler.
4. `src/jobs/queue.rs` + `migrations/0004_jobs.sql`: the queue.
5. `src/jobs/runner.rs`: the worker loop.
6. `src/jobs/privatize.rs`: the actual job.
7. `src/tumblr/client.rs`: the `TumblrApi` trait and its real implementation.
8. `tests/privatize.rs`: tests double as examples of how to call everything.

## 4. Life of a request: "start a job"

The browser POSTs the form on `/blogs/<name>/privatize` to `/jobs`.

1. **Router** (`web/mod.rs::routes`) maps `POST /jobs` to `jobs_routes::create`.
2. **Middleware** wraps every request (`web::build`): login rate limit -> body size limit ->
   session loading. Layers are applied inside-out, so the *last* `.layer(...)` is outermost.
3. **Extractors** run before the handler body. `create`'s arguments are
   `user: CurrentUser, session: Session, State(state), Form(form)`. Each one is built from the
   request by axum. `CurrentUser` (in `auth/session.rs`) reads the session cookie and looks the
   user up; if there is no logged-in user it returns a redirect and `create` never runs.
4. **Checks** inside `create`, in order: CSRF token, the blog belongs to this user (otherwise
   404, so you can't probe other people's blogs), the typed confirmation matches, live edits
   are enabled (`ALLOW_EDITS`).
5. **Enqueue** (`jobs/queue.rs::enqueue`): one `INSERT`. A *unique index* in the database
   ("one unfinished job per user") makes two simultaneous clicks safe: one insert wins, the
   other gets `EnqueueResult::AlreadyActive` and is redirected to the winner.
6. Redirect to `/jobs/<id>`, whose template polls `/jobs/<id>/progress` every few seconds
   (htmx swaps the returned HTML fragment in; no JavaScript written by us).

## 5. Life of a job: the worker

`jobs/runner.rs::run_forever` loops until told to stop:

```
loop:
  rescue jobs whose worker died (stale heartbeat)          queue::requeue_stale
  claim the next due job                                   queue::claim_next
  run ONE step of it, sending heartbeats while it runs     run_with_heartbeat
  record how the step ended                                record_outcome
```

**One step = one page of posts**, then the job goes back to `queued`. That is deliberate:
several users' jobs take turns, and a crash loses at most one page of work.

How a step ends is an enum (`StepOutcome`): `Continue`, `Done`, `WaitUntil(time)`,
`NeedsReauth`, `Retry(message)`. `record_outcome` is a `match` on it, one arm per case. Tumblr
errors convert into outcomes with `impl From<&TumblrError> for StepOutcome` (401 -> reconnect,
429 or our own budget -> wait, anything else -> retry with backoff).

### The claim query (worth reading slowly)

```sql
UPDATE jobs SET status = 'running', ...
WHERE id = (SELECT id FROM jobs WHERE status='queued' AND run_after <= now()
            ORDER BY last_run_at NULLS FIRST, created_at
            LIMIT 1
            FOR UPDATE SKIP LOCKED)
RETURNING ...
```

`FOR UPDATE SKIP LOCKED` is the trick behind most Postgres job queues: it locks the chosen row
and makes anyone else skip locked rows instead of waiting. `ORDER BY last_run_at NULLS FIRST`
is the fairness rule: whoever waited longest goes first.

### What the PrivatizePosts step does (`jobs/privatize.rs::run_step`)

1. If there are no `pending` post IDs saved, fetch one page of posts (walking *backwards by
   date*), decide which are eligible (`tumblr/pagination.rs::next_decision`), and save that
   list in the job's `progress` **before changing anything**.
2. Make each pending post private, one at a time. After each success, in one small database
   transaction: log it in `job_changed_items`, drop it from `pending`.
3. When `pending` is empty, save the new cursor and report `Continue` (or `Done`).

Step 1's "save the list first" is what lets a step be interrupted anywhere (budget ran out,
Tumblr down, process killed) and resume without fetching the page again or double-editing.

### Staying under Tumblr's limits (`jobs/limiter.rs`)

Every Tumblr call asks a `Budget` first. The worker's `WorkerBudget` counts rows in the
`api_calls` table over the last hour, the last 24 hours, and per user, and refuses with a
`retry_at` time when a limit is hit (the job then sleeps via `WaitUntil`). The web process uses
`RecordOnlyBudget`, which only records calls and never refuses.

## 6. Rust ideas, with the place to see each

**Modules and crates.** `lib.rs` declares `pub mod auth;` etc.; each is a file or a folder with
a `mod.rs`. `main.rs` does `use tumblr_site::...`: it is a *second crate* (the binary) that
depends on the library crate. We split it so that `tests/` can import the code too.

**Ownership and borrowing.** Look at function signatures: `fn encrypt(key: &[u8; 32],
plaintext: &str) -> Vec<u8>` borrows its inputs (`&`) and returns an owned value. `&str` is a
borrowed view of text; `String` owns it. `Vec<u8>` owns bytes; `&[u8]` borrows them.
When the compiler complains, it is nearly always "who owns this, and for how long?"

**`Result` and `?`.** There are no exceptions. A function that can fail returns
`Result<T, E>`; `?` means "if this is an error, return it from *this* function now". See any
function in `db/` or `tumblr/client.rs`. Errors are real types: `TumblrError` (derived with
`thiserror`) lists every way talking to Tumblr can fail, and callers `match` on it.

**`Option` instead of null.** `Option<Job>` from `claim_next` is either `Some(job)` or `None`.
`let Some(job) = ... else { return Ok(false) };` (in `step_once`) is the tidy way to bail out.

**Enums with data.** `StepOutcome`, `TumblrError`, `EnqueueResult`, `Cursor` carry different
data per variant, and `match` forces you to handle every case. If you add a variant, the
compiler lists every `match` you must update. This is the biggest idea to get comfortable with.

**Traits and generics.** `trait TumblrApi` (in `tumblr/client.rs`) describes "something that
can fetch posts and make them private". `HttpTumblr` is the real one; tests use a fake
(`tests/privatize.rs`). `PrivatizeRunner<A: TumblrApi>` works with either, decided at compile
time. That is why the job logic can be tested with no network.

**async/await and tokio.** `async fn` returns a *future*, which does nothing until `.await`ed.
`#[tokio::main]` starts the runtime that drives them. `tokio::spawn` runs a task in the
background. `tokio::select!` (in `runner.rs`) waits for whichever of several futures finishes
first: used for "step finished" vs "heartbeat timer", and "poll interval" vs "shutdown".

**Shared state with `Arc`.** `AppState` is cloned for every request, so big things sit behind
`Arc` (a reference-counted pointer: cloning copies the pointer, not the data). `PgPool` and
`reqwest::Client` are also cheap-to-clone handles.

**Extractors and `impl FromRequestParts`.** axum builds handler arguments by type. Implementing
a trait for `CurrentUser` (in `auth/session.rs`) is how "must be logged in" becomes a one-word
argument. Good example of Rust's trait system replacing a decorator or middleware.

**Derive macros.** `#[derive(Debug, Clone, Serialize, Deserialize)]` writes code for you.
`PrivatizeParams` turns into JSON and back for free (it is stored in `jobs.params`).
`#[derive(Template)]` (askama) turns a struct plus an HTML file into a compile-checked page:
a typo'd field name in a template is a *compile error*, not a runtime surprise.

**Compile-time-checked SQL.** `sqlx::query!`/`query_as!` (e.g. `db/users.rs`) check the SQL
against a real database *while compiling*. The `.sqlx/` folder caches the answers so builds
(CI, Docker) work without a database; `scripts/prepare-sqlx.sh` refreshes it. (`jobs/` uses
the runtime `query_as` instead, with a `job_columns!()` macro to share the column list.)

**Secrets in types.** Tokens are `SecretString` (the `secrecy` crate): it refuses to print
itself with `Debug`, and you must call `.expose_secret()` to use it, so leaking one into a log
requires writing that out on purpose. `Config` also has a hand-written `Debug` that omits keys.

**Testing.** Unit tests live next to the code in `#[cfg(test)] mod tests`. Files in `tests/`
are integration tests: each is its own program using only the public API.
`#[sqlx::test]` gives each test a fresh throwaway database. `wiremock` plays the part of
Tumblr. Run one file with `cargo test --test privatize`.

## 7. Database in five lines

- `0001_users`: users and their blogs. `0002_sessions`: login sessions (managed by a crate).
- `0003_connections`: encrypted Tumblr tokens per user.
- `0004_jobs`: `jobs` (status, `cursor`, `progress`, heartbeat...) and `job_changed_items`
  (every post we changed, with its previous state).
- `0005_api_calls`: one row per Tumblr call, used for rate limiting.
- Migrations are embedded in the binary (`sqlx::migrate!`) and applied by `tumblr_site migrate`.

## 8. Commands you will use

```bash
export PATH="/opt/homebrew/opt/rustup/bin:$PATH"   # rustup is keg-only on this machine
cd site
cargo check                      # type-check fast, no binary
cargo test                       # everything (needs the dev Postgres from docker compose)
cargo test --test queue          # one integration-test file
cargo test backoff               # tests whose name contains "backoff"
cargo clippy --all-targets -- -D warnings   # the linter CI uses
cargo fmt                        # format
cargo doc --open                 # browsable docs generated from the /// comments
```

## 9. Exercises (smallest first)

1. Change `RunnerConfig::default()`'s poll interval and find which test would notice (`grep`).
2. Add a field to `JobView` and show it in `templates/progress.html`. Watch the compiler guide
   you to every place that builds a `JobView`.
3. Add a new `StepOutcome` variant (say `Skipped`) and let the compiler show you each `match`
   to update.
4. Write a unit test for `backoff` with a different jitter, next to the existing ones.
5. Read `tests/privatize.rs`'s fake `TumblrApi`, then make it fail on the third call and write
   a test for what the job should do.
