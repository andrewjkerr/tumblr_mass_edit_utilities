//! A manual experiment against the REAL Tumblr API, to settle questions the automated tests
//! cannot (see docs/tumblr-api-notes.md). Run it ONLY against a throwaway blog.
//!
//!   cargo run --example probe_paging -- <your-tumblr-username> <throwaway-blog>
//!       Read-only: walks the first few pages with both paging styles and prints what it sees.
//!
//!   cargo run --example probe_paging -- <username> <blog> --privatize 10 --confirm-throwaway <blog>
//!       ALSO makes the first 10 eligible posts private, then looks at the list again to see
//!       whether privatized posts drop out and whether `page_number` paging shifts.
//!
//! You must have logged in to the site once (so your tokens are stored), and the usual
//! environment variables (see .env.example) must be set.

use std::sync::Arc;

use clap::Parser;
use tumblr_site::config::Config;
use tumblr_site::tumblr::client::{HttpTumblr, TumblrApi};
use tumblr_site::tumblr::pagination::{Cursor, Next, PagingState, eligible, next_decision};
use tumblr_site::tumblr::types::{PostsQuery, UserId};

#[derive(Parser)]
struct Args {
    /// Your Tumblr username (the one you logged in to the site with).
    username: String,
    /// The throwaway blog to look at.
    blog: String,
    /// Privatize this many eligible posts (needs --confirm-throwaway).
    #[arg(long)]
    privatize: Option<usize>,
    /// Retype the blog name to prove it really is a throwaway.
    #[arg(long)]
    confirm_throwaway: Option<String>,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let _ = dotenvy::dotenv();
    let args = Args::parse();
    let config = Arc::new(Config::from_env()?);
    let pool = tumblr_site::db::connect(&config.database_url).await?;
    let user: UserId = sqlx::query_scalar("SELECT id FROM users WHERE tumblr_name = $1")
        .bind(&args.username)
        .fetch_one(&pool)
        .await?;
    let tumblr = HttpTumblr::new(reqwest::Client::new(), config, pool);

    for (name, cursor) in [
        ("page_number", Cursor::PageNumber(None)),
        ("before", Cursor::Before(None)),
    ] {
        println!("== walking 4 pages with the `{name}` cursor ==");
        walk(&tumblr, user, &args.blog, cursor, 4).await?;
    }

    let Some(count) = args.privatize else {
        println!(
            "\n(read-only run; pass --privatize N --confirm-throwaway <blog> to change posts)"
        );
        return Ok(());
    };
    if args.confirm_throwaway.as_deref() != Some(args.blog.as_str()) {
        anyhow::bail!("refusing to change posts: --confirm-throwaway must equal the blog name");
    }

    // Remember what page 2 looks like (by page_number) BEFORE we change anything.
    let first = tumblr
        .posts(user, &args.blog, &PostsQuery::default())
        .await?;
    let page2_query = PostsQuery {
        page_number: first.next_page_number.clone(),
        ..PostsQuery::default()
    };
    let page2_before = tumblr.posts(user, &args.blog, &page2_query).await?;

    let victims: Vec<_> = first
        .posts
        .iter()
        .filter(|p| eligible(p))
        .take(count)
        .collect();
    for post in &victims {
        println!(
            "privatizing {} ({}) -- compare it in Tumblr's UI before/after for formatting damage",
            post.id, post.post_url
        );
        tumblr.make_private(user, &args.blog, &post.id).await?;
    }

    println!("\n== after privatizing {} posts ==", victims.len());
    let first_after = tumblr
        .posts(user, &args.blog, &PostsQuery::default())
        .await?;
    for post in &victims {
        let still_listed = first_after.posts.iter().any(|p| p.id == post.id);
        println!("post {} still in page 1 listing: {still_listed}", post.id);
    }
    let page2_after = tumblr.posts(user, &args.blog, &page2_query).await?;
    let ids = |page: &tumblr_site::tumblr::types::PostsPage| -> Vec<String> {
        page.posts.iter().map(|p| p.id.clone()).collect()
    };
    println!(
        "page 2 by the same page_number BEFORE: {:?}",
        ids(&page2_before)
    );
    println!(
        "page 2 by the same page_number AFTER:  {:?}",
        ids(&page2_after)
    );
    println!(
        "If these differ, page_number paging shifts as posts go private: use the `before` cursor."
    );
    Ok(())
}

async fn walk(
    tumblr: &HttpTumblr,
    user: UserId,
    blog: &str,
    cursor: Cursor,
    pages: usize,
) -> anyhow::Result<()> {
    let mut state = PagingState::start(cursor);
    for n in 1..=pages {
        let mut query = PostsQuery::default();
        state.apply_to(&mut query);
        let page = tumblr.posts(user, blog, &query).await?;
        let ids: Vec<&str> = page.posts.iter().map(|p| p.id.as_str()).collect();
        println!(
            "page {n}: {} posts {ids:?}, next_page_number={:?}",
            ids.len(),
            page.next_page_number
        );
        let decision = next_decision(&state, &page);
        println!(
            "   -> would change {} posts; next = {:?}",
            decision.post_ids.len(),
            decision.next
        );
        match decision.next {
            Next::Continue(next) => state = next,
            Next::Stop(_) => break,
        }
    }
    Ok(())
}
