#![allow(dead_code)]

use std::sync::atomic::{AtomicU8, Ordering};

use geekofio_store::ledger::{self, LedgerError};
use geekofio_store::reservation::{
    self, Charge, ReservationError, ReservationId, Settled, Token, Tokens,
};
use sqlx::PgPool;

use crate::books::{Books, micros};

pub fn token() -> Token {
    static NEXT: AtomicU8 = AtomicU8::new(1);
    Token([NEXT.fetch_add(1, Ordering::SeqCst); 16])
}

pub async fn reserve(
    pool: &PgPool,
    agent: &str,
    amount: i64,
) -> Result<ReservationId, ReservationError> {
    reservation::reserve(pool, agent, token(), micros(amount)).await
}

pub fn charge(micro_usd: i64) -> Charge {
    Charge {
        micro_usd,
        model: Some("claude-haiku-5-5".to_owned()),
        tokens: Some(Tokens {
            input: 1,
            output: 2,
            cache_read: 3,
            cache_write_5m: 4,
            cache_write_1h: 5,
        }),
    }
}

pub async fn settle(
    pool: &PgPool,
    id: ReservationId,
    amount: i64,
) -> Result<Settled, ReservationError> {
    reservation::settle(pool, id, &charge(amount)).await
}

pub fn assert_over_cap<T: std::fmt::Debug>(result: Result<T, ReservationError>) {
    assert!(
        matches!(
            result,
            Err(ReservationError::Ledger(LedgerError::CapExceeded))
        ),
        "{result:?}"
    );
}

pub fn assert_over_balance<T: std::fmt::Debug>(result: Result<T, ReservationError>) {
    assert!(
        matches!(
            result,
            Err(ReservationError::Ledger(LedgerError::WouldOverdraw))
        ),
        "{result:?}"
    );
}

/// `root` and `other` hold `held` each, under a cap of `cap`.
pub async fn two(books: Books, held: i64, cap: i64) -> Books {
    for agent in ["root", "other"] {
        ledger::fund(&books.steward, agent, micros(held), "", None)
            .await
            .unwrap();
    }
    crate::books::cap(&books, cap).await;
    books
}
