//! The rules for walking a blog's posts, ported from the Ruby `IterateThroughPosts`.
//!
//! Nothing in this file talks to the network or the database: it only looks at a page of
//! posts and says what to do with it. That keeps the tricky rules easy to test.

use serde::{Deserialize, Serialize};

use crate::tumblr::types::{Post, PostState, PostsPage, PostsQuery};

/// Stop after this many pages in a row with nothing to do. Tumblr returns the pinned post on
/// every page, so pages never come back empty; this is how we notice we have run out of
/// real posts.
pub const MAX_CONSECUTIVE_EMPTY_PAGES: u32 = 3;

/// Hard ceiling on pages per walk, a last-resort guard against any pagination surprise.
pub const MAX_PAGES: u32 = 1000;

/// Posts dated on or before this day are skipped (Tumblr was founded in 2007; older
/// timestamps are placeholders).
pub const CUTOFF_DATE: time::Date = time::macros::date!(2007 - 01 - 01);

/// Should we leave this post alone? Pinned posts, very old posts, and posts whose date we
/// cannot read (better to skip than to guess) are skipped.
pub fn should_skip_post(post: &Post) -> bool {
    if post.is_pinned {
        return true;
    }
    match parse_date(&post.date) {
        // Compare whole days: anything on 2007-01-01 itself is skipped too.
        Some(date_time) => date_time.date() <= CUTOFF_DATE,
        None => true,
    }
}

/// Tumblr writes dates like `2020-01-01 12:00:00 GMT`.
fn parse_date(date: &str) -> Option<time::PrimitiveDateTime> {
    let format =
        time::macros::format_description!("[year]-[month]-[day] [hour]:[minute]:[second] GMT");
    time::PrimitiveDateTime::parse(date, format).ok()
}

/// When the post was made, as a Unix timestamp (seconds since 1970).
fn unix_time(post: &Post) -> Option<i64> {
    parse_date(&post.date).map(|d| d.assume_utc().unix_timestamp())
}

/// A post we are allowed to change: it is published and not skipped.
pub fn eligible(post: &Post) -> bool {
    post.state == PostState::Published && !should_skip_post(post)
}

/// How we move from one page to the next.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Cursor {
    /// Follow Tumblr's `next page_number` links (what the Ruby CLI does).
    PageNumber(Option<String>),
    /// Ask for posts older than a Unix timestamp, moving it back after each page.
    Before(Option<i64>),
}

/// Where a walk of a blog's posts has got to. Saved in the job row so a crashed worker can
/// resume.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PagingState {
    pub cursor: Cursor,
    pub pages_seen: u32,
    pub consecutive_empty: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum StopReason {
    NoPosts,
    NoNextPage,
    EmptyPagesInARow,
    MaxPages,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Next {
    Continue(PagingState),
    Stop(StopReason),
}

/// What to do with one page: change these posts, then continue or stop.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PageDecision {
    pub post_ids: Vec<String>,
    /// The same posts as `post_ids`, in full (for showing them to the user).
    pub posts: Vec<Post>,
    pub next: Next,
}

impl PagingState {
    pub fn start(cursor: Cursor) -> PagingState {
        PagingState {
            cursor,
            pages_seen: 0,
            consecutive_empty: 0,
        }
    }

    /// Fill in the cursor part of a posts request.
    pub fn apply_to(&self, query: &mut PostsQuery) {
        match &self.cursor {
            Cursor::PageNumber(page_number) => query.page_number = page_number.clone(),
            Cursor::Before(before) => query.before = *before,
        }
    }
}

/// Look at the page we just fetched and decide what happens next.
pub fn next_decision(state: &PagingState, page: &PostsPage) -> PageDecision {
    let stop = |reason| PageDecision {
        post_ids: vec![],
        posts: vec![],
        next: Next::Stop(reason),
    };

    // Walking by date always ends by itself (the date must move back every page), so the two
    // safety limits below only apply to the page-number walk, where Tumblr's own cursor could
    // misbehave. Applying them to the date walk would end a re-run of a job early whenever
    // the newest posts were already private, or on blogs bigger than 50,000 posts.
    let walks_by_date = matches!(state.cursor, Cursor::Before(_));
    if !walks_by_date && state.pages_seen >= MAX_PAGES {
        return stop(StopReason::MaxPages);
    }
    if page.posts.is_empty() {
        return stop(StopReason::NoPosts);
    }

    let posts: Vec<Post> = page
        .posts
        .iter()
        .filter(|post| eligible(post))
        .cloned()
        .collect();
    let post_ids: Vec<String> = posts.iter().map(|post| post.id.clone()).collect();

    let consecutive_empty = if post_ids.is_empty() {
        state.consecutive_empty + 1
    } else {
        0
    };
    if !walks_by_date && consecutive_empty >= MAX_CONSECUTIVE_EMPTY_PAGES {
        return stop(StopReason::EmptyPagesInARow);
    }

    let next_cursor = match &state.cursor {
        Cursor::PageNumber(_) => page
            .next_page_number
            .clone()
            .map(|number| Cursor::PageNumber(Some(number))),
        Cursor::Before(current) => {
            // The oldest real post on this page. The pinned post is left out because it shows
            // up on every page, however recent it is, and would drag the cursor forward.
            let oldest = page
                .posts
                .iter()
                .filter(|p| !p.is_pinned)
                .filter_map(unix_time)
                .min();
            // Only move if the cursor actually goes back in time; otherwise we'd loop forever.
            oldest
                .filter(|oldest| current.is_none_or(|current| *oldest < current))
                .map(|oldest| Cursor::Before(Some(oldest)))
        }
    };

    let next = match next_cursor {
        Some(cursor) => Next::Continue(PagingState {
            cursor,
            pages_seen: state.pages_seen + 1,
            consecutive_empty,
        }),
        None => Next::Stop(StopReason::NoNextPage),
    };
    PageDecision {
        post_ids,
        posts,
        next,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn post(id: &str, state: PostState, pinned: bool, date: &str) -> Post {
        Post {
            id: id.into(),
            post_url: format!("https://b.tumblr.com/post/{id}"),
            reblog_key: "rk".into(),
            state,
            is_pinned: pinned,
            date: date.into(),
            summary: String::new(),
            tags: vec![],
        }
    }

    fn published(id: &str, date: &str) -> Post {
        post(id, PostState::Published, false, date)
    }

    const NORMAL: &str = "2020-01-01 12:00:00 GMT";

    fn page(posts: Vec<Post>, next: Option<&str>) -> PostsPage {
        PostsPage {
            posts,
            next_page_number: next.map(String::from),
        }
    }

    fn start_page_number() -> PagingState {
        PagingState::start(Cursor::PageNumber(None))
    }

    // ---- eligible / should_skip_post (ported from the Ruby specs) ----

    #[test]
    fn eligible_true_for_normal_published_post() {
        assert!(eligible(&published("1", NORMAL)));
    }

    #[test]
    fn eligible_false_for_private_post() {
        assert!(!eligible(&post("1", PostState::Private, false, NORMAL)));
    }

    #[test]
    fn eligible_false_for_other_state() {
        // drafts, queued posts and states we have never heard of
        assert!(!eligible(&post("1", PostState::Other, false, NORMAL)));
    }

    #[test]
    fn should_skip_true_for_pinned() {
        assert!(should_skip_post(&post(
            "1",
            PostState::Published,
            true,
            NORMAL
        )));
    }

    #[test]
    fn should_skip_true_for_date_on_2007_01_01() {
        assert!(should_skip_post(&published("1", "2007-01-01 23:59:59 GMT")));
    }

    #[test]
    fn should_skip_true_for_date_before_2007() {
        assert!(should_skip_post(&published("1", "2006-06-15 08:00:00 GMT")));
    }

    #[test]
    fn should_skip_false_for_date_after_2007() {
        assert!(!should_skip_post(&published(
            "1",
            "2007-01-02 00:00:00 GMT"
        )));
    }

    #[test]
    fn should_skip_true_for_unparseable_date() {
        assert!(should_skip_post(&published("1", "last tuesday")));
    }

    // ---- next_decision ----

    #[test]
    fn decision_stops_with_no_posts_on_empty_page() {
        let decision = next_decision(&start_page_number(), &page(vec![], Some("2")));
        assert_eq!(
            decision,
            PageDecision {
                post_ids: vec![],
                posts: vec![],
                next: Next::Stop(StopReason::NoPosts)
            }
        );
    }

    #[test]
    fn decision_carries_the_eligible_posts_in_full() {
        let posts = vec![
            published("1", NORMAL),
            post("2", PostState::Private, false, NORMAL),
        ];
        let decision = next_decision(&start_page_number(), &page(posts, None));
        assert_eq!(decision.posts.len(), 1);
        assert_eq!(decision.posts[0].id, "1");
        assert_eq!(decision.posts[0].summary, "");
    }

    #[test]
    fn decision_processes_only_eligible_posts() {
        let posts = vec![
            published("1", NORMAL),
            post("2", PostState::Private, false, NORMAL),
            post("3", PostState::Published, true, NORMAL), // pinned
            published("4", "2005-05-05 00:00:00 GMT"),     // too old
            post("5", PostState::Other, false, NORMAL),    // draft
            published("6", NORMAL),
        ];
        let decision = next_decision(&start_page_number(), &page(posts, Some("2")));
        assert_eq!(decision.post_ids, vec!["1", "6"]);
    }

    #[test]
    fn decision_follows_next_page_number() {
        let decision = next_decision(
            &start_page_number(),
            &page(vec![published("1", NORMAL)], Some("abc")),
        );
        assert_eq!(
            decision.next,
            Next::Continue(PagingState {
                cursor: Cursor::PageNumber(Some("abc".into())),
                pages_seen: 1,
                consecutive_empty: 0,
            })
        );
    }

    #[test]
    fn decision_stops_no_next_page_after_processing_last_page() {
        let decision = next_decision(
            &start_page_number(),
            &page(vec![published("1", NORMAL)], None),
        );
        // The last page's posts are still processed...
        assert_eq!(decision.post_ids, vec!["1"]);
        // ...and then we stop.
        assert_eq!(decision.next, Next::Stop(StopReason::NoNextPage));
    }

    #[test]
    fn three_pages_of_only_pinned_posts_stops_with_empty_pages_in_a_row() {
        let pinned_only = || {
            page(
                vec![post("p", PostState::Published, true, NORMAL)],
                Some("n"),
            )
        };
        let mut state = start_page_number();
        for expected_empty in 1..MAX_CONSECUTIVE_EMPTY_PAGES {
            let decision = next_decision(&state, &pinned_only());
            let Next::Continue(next) = decision.next else {
                panic!("should continue")
            };
            assert_eq!(next.consecutive_empty, expected_empty);
            state = next;
        }
        let decision = next_decision(&state, &pinned_only());
        assert_eq!(decision.next, Next::Stop(StopReason::EmptyPagesInARow));
        assert!(decision.post_ids.is_empty());
    }

    #[test]
    fn empty_count_resets_after_a_page_with_eligible_posts() {
        let mut state = start_page_number();
        state.consecutive_empty = 2;
        let decision = next_decision(&state, &page(vec![published("1", NORMAL)], Some("n")));
        let Next::Continue(next) = decision.next else {
            panic!("should continue")
        };
        assert_eq!(next.consecutive_empty, 0);
    }

    #[test]
    fn stops_at_max_pages() {
        let mut state = start_page_number();
        state.pages_seen = MAX_PAGES;
        let decision = next_decision(&state, &page(vec![published("1", NORMAL)], Some("n")));
        assert_eq!(
            decision,
            PageDecision {
                post_ids: vec![],
                posts: vec![],
                next: Next::Stop(StopReason::MaxPages)
            }
        );
    }

    #[test]
    fn processes_page_number_max_pages_minus_one() {
        let mut state = start_page_number();
        state.pages_seen = MAX_PAGES - 1;
        let decision = next_decision(&state, &page(vec![published("1", NORMAL)], Some("n")));
        assert_eq!(decision.post_ids, vec!["1"]);
        assert!(matches!(decision.next, Next::Continue(_)));
    }

    #[test]
    fn empty_blog_stops_immediately_with_no_ids() {
        let decision = next_decision(&start_page_number(), &page(vec![], None));
        assert_eq!(
            decision,
            PageDecision {
                post_ids: vec![],
                posts: vec![],
                next: Next::Stop(StopReason::NoPosts)
            }
        );
    }

    // ---- the `before` cursor ----

    #[test]
    fn before_cursor_moves_to_the_oldest_non_pinned_post() {
        let state = PagingState::start(Cursor::Before(None));
        let posts = vec![
            post("pin", PostState::Published, true, "2024-01-01 00:00:00 GMT"),
            published("1", "2020-01-03 00:00:00 GMT"),
            published("2", "2020-01-01 00:00:00 GMT"), // oldest, = 1577836800
        ];
        let decision = next_decision(&state, &page(posts, None));
        let Next::Continue(next) = decision.next else {
            panic!("should continue: {decision:?}")
        };
        assert_eq!(next.cursor, Cursor::Before(Some(1_577_836_800)));
    }

    #[test]
    fn before_cursor_stops_when_a_page_has_only_pinned_posts() {
        let state = PagingState::start(Cursor::Before(None));
        let decision = next_decision(
            &state,
            &page(vec![post("pin", PostState::Published, true, NORMAL)], None),
        );
        assert_eq!(decision.next, Next::Stop(StopReason::NoNextPage));
    }

    #[test]
    fn before_cursor_stops_when_it_cannot_move_back() {
        // The oldest post is not older than the cursor we already used: we'd loop forever.
        let state = PagingState::start(Cursor::Before(Some(1_577_836_800)));
        let decision = next_decision(
            &state,
            &page(vec![published("2", "2020-01-01 00:00:00 GMT")], None),
        );
        assert_eq!(decision.next, Next::Stop(StopReason::NoNextPage));
    }

    #[test]
    fn before_cursor_keeps_going_past_pages_with_nothing_eligible() {
        // The user ran the job before, so the newest posts are already private. The walk must
        // carry on down to the older, still public ones.
        let mut state = PagingState::start(Cursor::Before(Some(2_000_000_000)));
        state.consecutive_empty = MAX_CONSECUTIVE_EMPTY_PAGES;
        let decision = next_decision(
            &state,
            &page(
                vec![post(
                    "old",
                    PostState::Private,
                    false,
                    "2020-01-01 00:00:00 GMT",
                )],
                None,
            ),
        );
        assert!(matches!(decision.next, Next::Continue(_)), "{decision:?}");
    }

    #[test]
    fn before_cursor_is_not_limited_to_max_pages() {
        // The cursor strictly moves back in time, so the walk always ends by itself.
        let mut state = PagingState::start(Cursor::Before(Some(2_000_000_000)));
        state.pages_seen = MAX_PAGES;
        let decision = next_decision(
            &state,
            &page(vec![published("1", "2020-01-01 00:00:00 GMT")], None),
        );
        assert!(matches!(decision.next, Next::Continue(_)), "{decision:?}");
        assert_eq!(decision.post_ids, vec!["1"]);
    }

    // ---- applying the cursor to a request, and saving it ----

    #[test]
    fn apply_to_sets_page_number() {
        let mut query = PostsQuery::default();
        PagingState::start(Cursor::PageNumber(Some("abc".into()))).apply_to(&mut query);
        assert_eq!(query.page_number.as_deref(), Some("abc"));
        assert_eq!(query.before, None);
    }

    #[test]
    fn apply_to_sets_before() {
        let mut query = PostsQuery::default();
        PagingState::start(Cursor::Before(Some(99))).apply_to(&mut query);
        assert_eq!(query.before, Some(99));
        assert_eq!(query.page_number, None);
    }

    #[test]
    fn paging_state_survives_a_json_round_trip() {
        let state = PagingState {
            cursor: Cursor::Before(Some(5)),
            pages_seen: 7,
            consecutive_empty: 1,
        };
        let json = serde_json::to_value(&state).unwrap();
        assert_eq!(serde_json::from_value::<PagingState>(json).unwrap(), state);
    }
}
