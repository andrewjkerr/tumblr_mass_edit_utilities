//! Queries about users and their blogs.

use sqlx::PgPool;
use uuid::Uuid;

use crate::tumblr::types::BlogInfo;

#[derive(Debug, Clone)]
pub struct User {
    pub id: Uuid,
    pub tumblr_name: String,
}

#[derive(Debug, Clone)]
pub struct Blog {
    pub id: Uuid,
    pub name: String,
    pub url: String,
    pub is_primary: bool,
}

/// Create the user if they are new, then replace their stored blog list with `blogs`.
/// Runs in one transaction so a failure half-way leaves nothing changed.
pub async fn upsert_with_blogs(
    pool: &PgPool,
    name: &str,
    blogs: &[BlogInfo],
) -> Result<User, sqlx::Error> {
    let mut tx = pool.begin().await?;

    // "ON CONFLICT ... DO UPDATE" is how Postgres spells "insert or update"; the no-op update
    // is there so that RETURNING gives us the row in both cases.
    let user = sqlx::query_as!(
        User,
        "INSERT INTO users (tumblr_name) VALUES ($1)
         ON CONFLICT (tumblr_name) DO UPDATE SET tumblr_name = EXCLUDED.tumblr_name
         RETURNING id, tumblr_name",
        name
    )
    .fetch_one(&mut *tx)
    .await?;

    sqlx::query!("DELETE FROM blogs WHERE user_id = $1", user.id)
        .execute(&mut *tx)
        .await?;
    for blog in blogs {
        sqlx::query!(
            "INSERT INTO blogs (user_id, name, url, is_primary) VALUES ($1, $2, $3, $4)",
            user.id,
            blog.name,
            blog.url,
            blog.primary
        )
        .execute(&mut *tx)
        .await?;
    }

    tx.commit().await?;
    Ok(user)
}

pub async fn find(pool: &PgPool, id: Uuid) -> Result<Option<User>, sqlx::Error> {
    sqlx::query_as!(User, "SELECT id, tumblr_name FROM users WHERE id = $1", id)
        .fetch_optional(pool)
        .await
}

pub async fn blogs_for(pool: &PgPool, user_id: Uuid) -> Result<Vec<Blog>, sqlx::Error> {
    sqlx::query_as!(
        Blog,
        "SELECT id, name, url, is_primary FROM blogs WHERE user_id = $1 ORDER BY name",
        user_id
    )
    .fetch_all(pool)
    .await
}

/// Delete the user and, through `ON DELETE CASCADE`, everything of theirs: blogs, Tumblr
/// connection, jobs and the log of changed posts.
pub async fn delete(pool: &PgPool, user_id: Uuid) -> Result<(), sqlx::Error> {
    sqlx::query("DELETE FROM users WHERE id = $1")
        .bind(user_id)
        .execute(pool)
        .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn blog(name: &str, primary: bool) -> BlogInfo {
        BlogInfo {
            name: name.into(),
            url: format!("https://{name}.tumblr.com/"),
            primary,
        }
    }

    #[sqlx::test]
    async fn upsert_creates_user_and_blogs(pool: PgPool) {
        let user = upsert_with_blogs(&pool, "alice", &[blog("alice", true), blog("side", false)])
            .await
            .unwrap();

        assert_eq!(user.tumblr_name, "alice");
        let found = find(&pool, user.id).await.unwrap().unwrap();
        assert_eq!(found.id, user.id);
        let mut names: Vec<String> = blogs_for(&pool, user.id)
            .await
            .unwrap()
            .into_iter()
            .map(|b| b.name)
            .collect();
        names.sort();
        assert_eq!(names, vec!["alice", "side"]);
    }

    #[sqlx::test]
    async fn upsert_twice_does_not_duplicate_user(pool: PgPool) {
        let first = upsert_with_blogs(&pool, "alice", &[blog("alice", true)])
            .await
            .unwrap();
        let second = upsert_with_blogs(&pool, "alice", &[blog("renamed", true)])
            .await
            .unwrap();

        assert_eq!(first.id, second.id);
        let users: i64 = sqlx::query_scalar!("SELECT count(*) FROM users")
            .fetch_one(&pool)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(users, 1);
        // The second call's blog list replaces the first.
        let names: Vec<String> = blogs_for(&pool, first.id)
            .await
            .unwrap()
            .into_iter()
            .map(|b| b.name)
            .collect();
        assert_eq!(names, vec!["renamed"]);
    }

    #[sqlx::test]
    async fn blogs_for_other_user_is_empty(pool: PgPool) {
        upsert_with_blogs(&pool, "alice", &[blog("alice", true)])
            .await
            .unwrap();
        let bob = upsert_with_blogs(&pool, "bob", &[]).await.unwrap();

        assert!(blogs_for(&pool, bob.id).await.unwrap().is_empty());
    }
}
