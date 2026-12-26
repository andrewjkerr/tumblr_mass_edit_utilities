//! The PrivatizePosts job: walk a blog's posts a page at a time and make the eligible ones
//! private, writing down every post we change.

use serde::{Deserialize, Serialize};
use sqlx::PgPool;

use crate::db::changed_items::{self, ChangedItem};
use crate::db::jobs::Job;
use crate::jobs::limiter::Limits;
use crate::jobs::queue;
use crate::jobs::runner::{JobKindRunner, StepOutcome};
use crate::tumblr::client::TumblrApi;
use crate::tumblr::error::TumblrError;
use crate::tumblr::pagination::{Cursor, Next, PagingState, next_decision};
use crate::tumblr::types::PostsQuery;

/// What the user asked for; stored as JSON in `jobs.params`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrivatizeParams {
    pub blog: String,
    /// Only look at posts with this tag.
    #[serde(default)]
    pub tag: Option<String>,
    /// Only look at posts older than this Unix timestamp.
    #[serde(default)]
    pub before: Option<i64>,
    /// Walk the blog and count what would change, without changing anything.
    #[serde(default)]
    pub dry_run: bool,
}

/// Runs one page of a PrivatizePosts job per step.
pub struct PrivatizeRunner<A: TumblrApi> {
    api: A,
    pool: PgPool,
}

impl<A: TumblrApi> PrivatizeRunner<A> {
    pub fn new(api: A, pool: PgPool) -> Self {
        PrivatizeRunner { api, pool }
    }
}

/// How far a job has got, shown on the job page. Counts add up across steps.
#[derive(Debug, Default, Serialize, Deserialize)]
struct Progress {
    pages: i64,
    /// Posts made private so far.
    changed: i64,
    /// For a dry run: posts that would be made private.
    would_change: i64,
}

impl<A: TumblrApi> JobKindRunner for PrivatizeRunner<A> {
    /// One step = one page of posts.
    async fn run_step(&self, job: &Job) -> anyhow::Result<StepOutcome> {
        let params: PrivatizeParams = serde_json::from_value(job.params.clone())?;
        let progress: Progress = serde_json::from_value(job.progress.clone()).unwrap_or_default();

        // Where to start: the saved position, or the very beginning. We walk by date
        // ("posts before this time"), moving the time back page by page.
        let state: PagingState = match &job.cursor {
            Some(saved) => serde_json::from_value(saved.clone())?,
            None => PagingState::start(Cursor::Before(params.before)),
        };
        let mut query = PostsQuery {
            tag: params.tag.clone(),
            ..PostsQuery::default()
        };
        state.apply_to(&mut query);

        // A Tumblr error here is not a crash: it decides what the job does next.
        let page = match self.api.posts(job.user_id, &params.blog, &query).await {
            Ok(page) => page,
            Err(error) => return Ok(StepOutcome::from(&error)),
        };
        let decision = next_decision(&state, &page);

        // Change the posts one at a time, remembering each one that really changed.
        let mut changed: Vec<ChangedItem> = vec![];
        let mut failure: Option<TumblrError> = None;
        if !params.dry_run {
            for post_id in &decision.post_ids {
                match self
                    .api
                    .make_private(job.user_id, &params.blog, post_id)
                    .await
                {
                    // Only published posts are ever eligible, so that is what they were.
                    Ok(()) => changed.push(ChangedItem {
                        post_id: post_id.clone(),
                        previous_state: "published".to_string(),
                    }),
                    Err(error) => {
                        failure = Some(error);
                        break;
                    }
                }
            }
        }

        let (next_state, outcome) = match &decision.next {
            Next::Continue(next) => (next.clone(), StepOutcome::Continue),
            Next::Stop(_) => (state.clone(), StepOutcome::Done),
        };
        let new_progress = Progress {
            pages: progress.pages + 1,
            changed: progress.changed + changed.len() as i64,
            would_change: progress.would_change
                + if params.dry_run {
                    decision.post_ids.len() as i64
                } else {
                    0
                },
        };

        // One transaction: the log of changed posts and the new position go in together, or
        // not at all. If a post failed half-way, the posts that did change are still logged
        // (they really are private now), but the position stays put so the page is looked at
        // again; the already-private posts are no longer eligible, so nothing is edited twice.
        let mut tx = self.pool.begin().await?;
        changed_items::record(&mut tx, job.id, &params.blog, &changed).await?;
        if failure.is_none() {
            queue::save_step(
                &mut tx,
                job.id,
                &serde_json::to_value(&next_state)?,
                &serde_json::to_value(&new_progress)?,
            )
            .await?;
        }
        tx.commit().await?;

        match failure {
            Some(error) => Ok(StepOutcome::from(&error)),
            None => Ok(outcome),
        }
    }
}

/// A rough guess at how much work a job is.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Estimate {
    /// Tumblr calls needed, worst case (every post is eligible).
    pub calls: i64,
    pub hours: f64,
}

/// How long a blog with `total_posts` posts would take, given the call limits and how much of
/// the user's daily allowance is already used (`used_today`). A guess, not a promise.
pub fn estimate(total_posts: i64, limits: &Limits, used_today: i64) -> Estimate {
    let total = total_posts.max(0);
    // One call per page of 50 posts, plus one edit per post.
    let calls = (total + 49) / 50 + total;

    let hourly = i64::from(limits.hourly.max(1));
    let per_day = i64::from(limits.per_user_daily.max(1));
    let free_today = (per_day - used_today).max(0);

    let hours_by_rate = calls as f64 / hourly as f64;
    // Whatever does not fit in today's allowance spills over into whole later days.
    let extra_days = if calls > free_today {
        (calls - free_today + per_day - 1) / per_day
    } else {
        0
    };
    Estimate {
        calls,
        hours: hours_by_rate.max(extra_days as f64 * 24.0),
    }
}

impl Estimate {
    /// "under an hour", "about 3 hours", "about 6 days".
    pub fn describe(&self) -> String {
        if self.hours < 1.0 {
            "under an hour".to_string()
        } else if self.hours < 48.0 {
            format!("about {} hours", self.hours.round() as i64)
        } else {
            format!("about {} days", (self.hours / 24.0).round() as i64)
        }
    }
}
