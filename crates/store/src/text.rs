//! Text that can be deleted, for what the audit log must not hold, charter 3.7.
//!
//! The log may keep a [`Fingerprint`]. It confirms no guess at what was written once no copy of
//! its key remains. [`delete`] removes the row, but the database's write-ahead log, backups,
//! replicas and dead rows keep the key and the body for a time. The body travels as a bound
//! parameter, which a server that logs statement parameters writes to its log, so the deployment
//! must not log parameters for the statements on `geekofio.kept_text`.

use std::fmt;

use hmac::{Hmac, KeyInit, Mac};
use sha2::Sha256;
use sqlx::{PgConnection, PgPool};

use crate::durable::{self, Transaction};

/// Why a call failed. After `Database` a text may or may not have been kept or deleted.
#[derive(Debug, thiserror::Error)]
pub enum TextError {
    #[error("a text cannot be longer than 4096 bytes")]
    TooLong,
    #[error("the row's key cannot make a fingerprint")]
    Key,
    #[error("another writer held the text for too long")]
    Busy,
    #[error("the database refused or could not be reached: {0}")]
    Database(#[source] sqlx::Error),
}

impl From<sqlx::Error> for TextError {
    fn from(error: sqlx::Error) -> Self {
        if durable::timed_out(&error) {
            return Self::Busy;
        }
        let constraint = error.as_database_error().and_then(|e| e.constraint());
        if constraint == Some("kept_text_body_size") {
            return Self::TooLong;
        }
        Self::Database(error)
    }
}

/// Lowercase, two digits for each byte.
#[must_use]
pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TextId(pub i64);

/// HMAC-SHA-256 of a text under the key of its row. It shows as hex.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Fingerprint(pub [u8; 32]);

impl fmt::Display for Fingerprint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.iter().try_for_each(|byte| write!(f, "{byte:02x}"))
    }
}

const KEEP: &str = "insert into geekofio.kept_text (body) values ($1) returning id, key";

const READ: &str = "select body from geekofio.kept_text where id operator(pg_catalog.=) $1";

const DELETE: &str = "delete from geekofio.kept_text where id operator(pg_catalog.=) $1";

/// Keeps `body`, at most 4096 bytes of it. The pool must hold the gateway's or the steward's
/// role. A role holder's text is kept only with the stop that names it.
pub async fn keep(pool: &PgPool, body: &str) -> Result<(TextId, Fingerprint), TextError> {
    let mut transaction = durable::begin_bounded(pool, durable::PATIENCE).await?;
    let kept = add(&mut transaction, body).await?;
    transaction.commit().await?;
    Ok(kept)
}

/// [`keep`] inside the caller's transaction.
///
/// The row's `by_steward` column is set where the steward or a role holder inserts, and it hides
/// the row from the gateway. A writer that runs as the table's owner or inside a definer function
/// sets the column explicitly.
pub async fn keep_in(
    transaction: &mut Transaction,
    body: &str,
) -> Result<(TextId, Fingerprint), TextError> {
    let doubted = transaction.doubt();
    let kept = add(transaction, body).await;
    transaction.settle(doubted, kept.is_ok());
    kept
}

async fn add(
    transaction: &mut PgConnection,
    body: &str,
) -> Result<(TextId, Fingerprint), TextError> {
    let (id, key): (i64, Vec<u8>) = sqlx::query_as(KEEP)
        .bind(body)
        .fetch_one(&mut *transaction)
        .await?;
    Ok((TextId(id), fingerprint(&key, body.as_bytes())?))
}

fn fingerprint(key: &[u8], body: &[u8]) -> Result<Fingerprint, TextError> {
    let mut mac = Hmac::<Sha256>::new_from_slice(key).map_err(|_| TextError::Key)?;
    mac.update(body);
    Ok(Fingerprint(mac.finalize().into_bytes().into()))
}

/// The text, or `None` if there is none that the pool's role may read: it was deleted, a person
/// wrote it and the role is the gateway's, or the role is a role holder's.
pub async fn read(pool: &PgPool, id: TextId) -> Result<Option<String>, TextError> {
    Ok(sqlx::query_scalar(READ)
        .bind(id.0)
        .fetch_optional(pool)
        .await?)
}

/// Deletes the text and its key, and reports whether there was one. The pool must hold the
/// steward's role.
pub async fn delete(pool: &PgPool, id: TextId) -> Result<bool, TextError> {
    let mut transaction = durable::begin_bounded(pool, durable::PATIENCE).await?;
    let deleted = sqlx::query(DELETE)
        .bind(id.0)
        .execute(&mut *transaction)
        .await?
        .rows_affected();
    transaction.commit().await?;
    Ok(deleted == 1)
}

/// Whether `body` is the text, or `None` wherever [`read`] gives `None`.
pub async fn matches(pool: &PgPool, id: TextId, body: &str) -> Result<Option<bool>, TextError> {
    Ok(read(pool, id).await?.map(|kept| kept == body))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hex_has_two_digits_for_each_byte() {
        assert_eq!(hex(&[]), "");
        assert_eq!(hex(&[0x00, 0x0f, 0xa0, 0xff]), "000fa0ff");
    }

    // RFC 4231, test cases 1, 2 and 6.
    #[test]
    fn the_fingerprint_is_hmac_sha256() {
        let cases: [(&[u8], &[u8], &str); 3] = [
            (
                &[0x0b; 20],
                b"Hi There",
                "b0344c61d8db38535ca8afceaf0bf12b881dc200c9833da726e9376c2e32cff7",
            ),
            (
                b"Jefe",
                b"what do ya want for nothing?",
                "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843",
            ),
            (
                &[0xaa; 131],
                b"Test Using Larger Than Block-Size Key - Hash Key First",
                "60e431591ee0b67f0d8a26aacbf5b77f8e0bc6213728c5140546040f0ee37f54",
            ),
        ];
        for (key, body, expected) in cases {
            assert_eq!(fingerprint(key, body).unwrap().to_string(), expected);
        }
    }
}
