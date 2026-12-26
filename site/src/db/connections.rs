//! Each user's encrypted Tumblr tokens.

use secrecy::{ExposeSecret, SecretString};
use sqlx::{PgPool, Postgres, Transaction};
use time::OffsetDateTime;
use uuid::Uuid;

use crate::crypto::{self, CryptoError};
use crate::tumblr::types::TokenSet;

/// Which encryption key the stored tokens were encrypted with.
pub const CURRENT_KEY_VERSION: i32 = 1;

#[derive(Debug, thiserror::Error)]
pub enum ConnectionError {
    #[error("database error: {0}")]
    Db(#[from] sqlx::Error),
    #[error(transparent)]
    Crypto(#[from] CryptoError),
    #[error("Tumblr did not give us a refresh token (was the offline_access scope granted?)")]
    MissingRefreshToken,
}

/// A user's tokens, decrypted.
#[derive(Debug)]
pub struct StoredConnection {
    pub access_token: SecretString,
    pub refresh_token: SecretString,
    pub expires_at: OffsetDateTime,
    pub needs_reauth: bool,
}

/// Store (or replace) a user's tokens. A successful save clears `needs_reauth`. If Tumblr
/// sent no new refresh token, the previously stored one is kept.
pub async fn save(
    pool: &PgPool,
    key: &[u8; 32],
    user_id: Uuid,
    tokens: &TokenSet,
) -> Result<(), ConnectionError> {
    let mut tx = pool.begin().await?;
    write_tokens(&mut tx, key, user_id, tokens).await?;
    tx.commit().await?;
    Ok(())
}

pub async fn load(
    pool: &PgPool,
    key: &[u8; 32],
    user_id: Uuid,
) -> Result<Option<StoredConnection>, ConnectionError> {
    let row = sqlx::query!(
        "SELECT access_token_enc, refresh_token_enc, expires_at, needs_reauth
         FROM tumblr_connections WHERE user_id = $1",
        user_id
    )
    .fetch_optional(pool)
    .await?;
    row.map(|row| {
        decrypt_row(
            key,
            row.access_token_enc,
            row.refresh_token_enc,
            row.expires_at,
            row.needs_reauth,
        )
    })
    .transpose()
}

pub async fn mark_needs_reauth(pool: &PgPool, user_id: Uuid) -> Result<(), sqlx::Error> {
    sqlx::query!(
        "UPDATE tumblr_connections SET needs_reauth = true, updated_at = now() WHERE user_id = $1",
        user_id
    )
    .execute(pool)
    .await?;
    Ok(())
}

/// Holds a database lock on one user's connection row until committed or dropped. Anyone
/// else asking for the same lock waits. This is how the web process and the worker avoid
/// both refreshing the same token at the same moment.
pub struct RefreshLock {
    tx: Transaction<'static, Postgres>,
    key: [u8; 32],
    user_id: Uuid,
    connection: StoredConnection,
}

/// Lock the user's connection row and read it. `None` if the user has no connection.
pub async fn lock_for_refresh(
    pool: &PgPool,
    key: &[u8; 32],
    user_id: Uuid,
) -> Result<Option<RefreshLock>, ConnectionError> {
    let mut tx = pool.begin().await?;
    // `FOR UPDATE` is the lock: other transactions asking for the same row wait here until
    // this transaction commits or rolls back.
    let row = sqlx::query!(
        "SELECT access_token_enc, refresh_token_enc, expires_at, needs_reauth
         FROM tumblr_connections WHERE user_id = $1 FOR UPDATE",
        user_id
    )
    .fetch_optional(&mut *tx)
    .await?;
    let Some(row) = row else {
        return Ok(None);
    };
    let connection = decrypt_row(
        key,
        row.access_token_enc,
        row.refresh_token_enc,
        row.expires_at,
        row.needs_reauth,
    )?;
    Ok(Some(RefreshLock {
        tx,
        key: *key,
        user_id,
        connection,
    }))
}

impl RefreshLock {
    /// The tokens as they were when the lock was taken (so a refresh that finished while we
    /// were waiting is visible here).
    pub fn connection(&self) -> &StoredConnection {
        &self.connection
    }

    pub async fn save_tokens(&mut self, tokens: &TokenSet) -> Result<(), ConnectionError> {
        write_tokens(&mut self.tx, &self.key, self.user_id, tokens).await
    }

    pub async fn mark_needs_reauth(&mut self) -> Result<(), ConnectionError> {
        sqlx::query!(
            "UPDATE tumblr_connections SET needs_reauth = true, updated_at = now() WHERE user_id = $1",
            self.user_id
        )
        .execute(&mut *self.tx)
        .await?;
        Ok(())
    }

    /// Make the changes permanent and release the lock. Dropping without calling this rolls
    /// everything back.
    pub async fn commit(self) -> Result<(), ConnectionError> {
        self.tx.commit().await?;
        Ok(())
    }
}

fn decrypt_row(
    key: &[u8; 32],
    access_token_enc: Vec<u8>,
    refresh_token_enc: Vec<u8>,
    expires_at: OffsetDateTime,
    needs_reauth: bool,
) -> Result<StoredConnection, ConnectionError> {
    Ok(StoredConnection {
        access_token: crypto::decrypt(key, &access_token_enc)?,
        refresh_token: crypto::decrypt(key, &refresh_token_enc)?,
        expires_at,
        needs_reauth,
    })
}

/// Encrypt and upsert tokens using an open transaction (shared by `save` and `RefreshLock`).
async fn write_tokens(
    tx: &mut Transaction<'static, Postgres>,
    key: &[u8; 32],
    user_id: Uuid,
    tokens: &TokenSet,
) -> Result<(), ConnectionError> {
    let access_enc = crypto::encrypt(key, tokens.access_token.expose_secret());
    let refresh_enc = match &tokens.refresh_token {
        Some(refresh) => crypto::encrypt(key, refresh.expose_secret()),
        // No new refresh token: keep the stored one (it is already encrypted).
        None => sqlx::query_scalar!(
            "SELECT refresh_token_enc FROM tumblr_connections WHERE user_id = $1",
            user_id
        )
        .fetch_optional(&mut **tx)
        .await?
        .ok_or(ConnectionError::MissingRefreshToken)?,
    };
    let expires_at = OffsetDateTime::now_utc() + time::Duration::seconds(tokens.expires_in_secs);

    sqlx::query!(
        "INSERT INTO tumblr_connections
             (user_id, access_token_enc, refresh_token_enc, expires_at, key_version, needs_reauth)
         VALUES ($1, $2, $3, $4, $5, false)
         ON CONFLICT (user_id) DO UPDATE SET
             access_token_enc = EXCLUDED.access_token_enc,
             refresh_token_enc = EXCLUDED.refresh_token_enc,
             expires_at = EXCLUDED.expires_at,
             key_version = EXCLUDED.key_version,
             needs_reauth = false,
             updated_at = now()",
        user_id,
        access_enc,
        refresh_enc,
        expires_at,
        CURRENT_KEY_VERSION
    )
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// Does this user have to log in to Tumblr again? (`false` if they have no connection.)
pub async fn needs_reauth(pool: &PgPool, user_id: Uuid) -> Result<bool, sqlx::Error> {
    let flag: Option<bool> =
        sqlx::query_scalar("SELECT needs_reauth FROM tumblr_connections WHERE user_id = $1")
            .bind(user_id)
            .fetch_optional(pool)
            .await?;
    Ok(flag.unwrap_or(false))
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use secrecy::ExposeSecret;

    use super::*;
    use crate::db::users;

    const KEY: [u8; 32] = [7; 32];

    fn tokens(access: &str, refresh: Option<&str>, expires_in_secs: i64) -> TokenSet {
        TokenSet {
            access_token: SecretString::from(access.to_string()),
            refresh_token: refresh.map(|r| SecretString::from(r.to_string())),
            expires_in_secs,
        }
    }

    async fn make_user(pool: &PgPool) -> Uuid {
        users::upsert_with_blogs(pool, "alice", &[])
            .await
            .unwrap()
            .id
    }

    fn contains(haystack: &[u8], needle: &[u8]) -> bool {
        haystack.windows(needle.len()).any(|w| w == needle)
    }

    #[sqlx::test]
    async fn saved_tokens_are_not_plaintext_in_db(pool: PgPool) {
        let user = make_user(&pool).await;
        save(
            &pool,
            &KEY,
            user,
            &tokens("access-secret-123", Some("refresh-secret-456"), 3600),
        )
        .await
        .unwrap();

        let row = sqlx::query!(
            "SELECT access_token_enc, refresh_token_enc FROM tumblr_connections WHERE user_id = $1",
            user
        )
        .fetch_one(&pool)
        .await
        .unwrap();

        assert!(!contains(&row.access_token_enc, b"access-secret-123"));
        assert!(!contains(&row.refresh_token_enc, b"refresh-secret-456"));
    }

    #[sqlx::test]
    async fn load_returns_saved_tokens(pool: PgPool) {
        let user = make_user(&pool).await;
        let before = OffsetDateTime::now_utc();
        save(&pool, &KEY, user, &tokens("acc", Some("ref"), 2520))
            .await
            .unwrap();

        let loaded = load(&pool, &KEY, user).await.unwrap().unwrap();

        assert_eq!(loaded.access_token.expose_secret(), "acc");
        assert_eq!(loaded.refresh_token.expose_secret(), "ref");
        assert!(!loaded.needs_reauth);
        let secs_until_expiry = (loaded.expires_at - before).whole_seconds();
        assert!(
            (2519..=2525).contains(&secs_until_expiry),
            "{secs_until_expiry}"
        );
    }

    #[sqlx::test]
    async fn load_returns_none_without_a_connection(pool: PgPool) {
        let user = make_user(&pool).await;
        assert!(load(&pool, &KEY, user).await.unwrap().is_none());
    }

    #[sqlx::test]
    async fn save_without_refresh_token_keeps_the_existing_one(pool: PgPool) {
        let user = make_user(&pool).await;
        save(&pool, &KEY, user, &tokens("acc1", Some("ref1"), 100))
            .await
            .unwrap();

        save(&pool, &KEY, user, &tokens("acc2", None, 100))
            .await
            .unwrap();

        let loaded = load(&pool, &KEY, user).await.unwrap().unwrap();
        assert_eq!(loaded.access_token.expose_secret(), "acc2");
        assert_eq!(loaded.refresh_token.expose_secret(), "ref1");
    }

    #[sqlx::test]
    async fn first_save_without_refresh_token_is_an_error(pool: PgPool) {
        let user = make_user(&pool).await;
        let result = save(&pool, &KEY, user, &tokens("acc", None, 100)).await;
        assert!(matches!(result, Err(ConnectionError::MissingRefreshToken)));
    }

    #[sqlx::test]
    async fn needs_reauth_is_set_by_mark_and_cleared_by_save(pool: PgPool) {
        let user = make_user(&pool).await;
        save(&pool, &KEY, user, &tokens("acc", Some("ref"), 100))
            .await
            .unwrap();

        mark_needs_reauth(&pool, user).await.unwrap();
        assert!(load(&pool, &KEY, user).await.unwrap().unwrap().needs_reauth);

        save(&pool, &KEY, user, &tokens("acc2", Some("ref2"), 100))
            .await
            .unwrap();
        assert!(!load(&pool, &KEY, user).await.unwrap().unwrap().needs_reauth);
    }

    #[sqlx::test]
    async fn marking_needs_reauth_through_the_lock_is_visible_after_commit(pool: PgPool) {
        let user = make_user(&pool).await;
        save(&pool, &KEY, user, &tokens("acc", Some("ref"), 100))
            .await
            .unwrap();

        let mut lock = lock_for_refresh(&pool, &KEY, user).await.unwrap().unwrap();
        lock.mark_needs_reauth().await.unwrap();
        lock.commit().await.unwrap();

        assert!(load(&pool, &KEY, user).await.unwrap().unwrap().needs_reauth);
    }

    #[sqlx::test]
    async fn lock_for_refresh_returns_none_without_a_connection(pool: PgPool) {
        let user = make_user(&pool).await;
        assert!(lock_for_refresh(&pool, &KEY, user).await.unwrap().is_none());
    }

    #[sqlx::test]
    async fn refresh_lock_serialises_two_callers(pool: PgPool) {
        let user = make_user(&pool).await;
        save(&pool, &KEY, user, &tokens("old", Some("r1"), 100))
            .await
            .unwrap();

        // The first caller takes the lock and holds it.
        let mut first = lock_for_refresh(&pool, &KEY, user).await.unwrap().unwrap();

        // A second caller starts at the same moment...
        let pool2 = pool.clone();
        let second = tokio::spawn(async move {
            let lock = lock_for_refresh(&pool2, &KEY, user).await.unwrap().unwrap();
            lock.connection().access_token.expose_secret().to_string()
        });
        tokio::time::sleep(Duration::from_millis(300)).await;
        // ...and has to wait.
        assert!(
            !second.is_finished(),
            "second caller should be blocked by the lock"
        );

        // Once the first caller stores the refreshed token and commits, the second caller
        // sees the NEW token and therefore doesn't need to refresh again.
        first
            .save_tokens(&tokens("new", Some("r2"), 100))
            .await
            .unwrap();
        first.commit().await.unwrap();
        assert_eq!(second.await.unwrap(), "new");
    }
}
