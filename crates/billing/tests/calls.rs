//! A call is reserved for, made and charged.

mod common;

use std::time::Duration;

use common::model::{Answer, Server, reply, usage};
use common::*;
use geekofio_billing::{Record, Refusal};
use geekofio_model::ModelError;
use geekofio_store::ledger::{self, Account};
use geekofio_store::reservation::{self, Settled};
use serde_json::json;
use sqlx::PgPool;

/// What `usage(10, 2)` from the cheapest model costs.
const SMALL: i64 = 2;

/// The model and token counts of the one settlement.
async fn kept(owner: &PgPool) -> (Option<String>, Option<i64>, Option<i64>) {
    sqlx::query_as("select model, input_tokens, output_tokens from geekofio.model_settlement")
        .fetch_one(owner)
        .await
        .unwrap()
}

#[sqlx::test(migrations = false)]
async fn a_call_under_budget_is_charged_exactly(pool: PgPool) {
    prepare(&pool).await;
    let server = Server::start().await;
    let billing = billing(&pool, &server).await;
    let answer = Answer::ok(&reply(MODEL, usage(10, 2))).after(Duration::from_millis(500));
    server.answer(answer);
    let bound = bound(&server);
    let worker = uid("worker");

    let watching = async {
        until(async || !server.messages().is_empty()).await;
        // Reserved, and on disk, before the request reached the server.
        let open = reservation::open(&pool, 10).await.unwrap();
        assert_eq!(open.len(), 1);
        assert_eq!(open[0].micro_usd, bound);
        assert_eq!(open[0].agent, worker.to_string());
    };
    let (answer, ()) = tokio::join!(billing.ask(&worker, ask_for()), watching);
    let answer = answer.unwrap();

    assert_eq!(answer.charged_micro_usd, 2);
    assert_eq!(answer.record, Record::Settled(Settled::default()));
    assert_eq!(answer.reply.model, MODEL);
    assert_eq!(answer.reply.content().len(), 1);
    assert_eq!(charges(&pool).await, (vec![SMALL], vec![SMALL]));
    assert_eq!(reservation::open(&pool, 10).await.unwrap(), []);
    assert_eq!(spent(&pool).await, SMALL);
    let account = worker.to_string();
    let free = ledger::balance(&pool, Account::Agent(&account)).await;
    assert_eq!(free.unwrap(), PLENTY - SMALL);
    assert_eq!(kept(&pool).await, (Some(MODEL.into()), Some(10), Some(2)));
    let counts: (i64, i64, i64) = sqlx::query_as(
        "select cache_read_tokens, cache_write_5m_tokens, cache_write_1h_tokens
           from geekofio.model_settlement",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(counts, (0, 0, 0));
}

#[sqlx::test(migrations = false)]
async fn each_token_count_is_kept_in_its_own_column(pool: PgPool) {
    prepare(&pool).await;
    let server = Server::start().await;
    let billing = billing(&pool, &server).await;
    let usage = json!({
        "input_tokens": 1,
        "output_tokens": 2,
        "cache_read_input_tokens": 3,
        "cache_creation_input_tokens": 9,
        "cache_creation": {
            "ephemeral_5m_input_tokens": 4,
            "ephemeral_1h_input_tokens": 5,
        },
    });
    server.answer(Answer::ok(&reply(MODEL, usage)));

    billing.ask(&uid("worker"), ask_for()).await.unwrap();

    let counts: (i64, i64, i64, i64, i64) = sqlx::query_as(
        "select input_tokens, output_tokens, cache_read_tokens, cache_write_5m_tokens,
                cache_write_1h_tokens from geekofio.model_settlement",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(counts, (1, 2, 3, 4, 5));
}

/// Two calls at once, where `narrow` leaves room for one of them.
async fn one_of_two(pool: &PgPool, agents: [&str; 2], narrow: &str) -> Refusal {
    let server = Server::start().await;
    let billing = billing(pool, &server).await;
    let bound = bound(&server);
    run(
        pool,
        narrow.replace("ROOM", &(bound + bound / 2).to_string()),
    )
    .await;
    for _ in 0..2 {
        let answer = Answer::ok(&reply(MODEL, usage(10, 2))).after(Duration::from_millis(800));
        server.answer(answer);
    }
    let (first, second) = (uid(agents[0]), uid(agents[1]));

    let (first, second) = tokio::join!(
        billing.ask(&first, ask_for()),
        billing.ask(&second, ask_for())
    );

    assert_eq!(server.messages().len(), 1);
    assert_eq!(reservations(pool).await, 1);
    assert_eq!(charges(pool).await, (vec![SMALL], vec![SMALL]));
    match (first, second) {
        (Ok(_), Err(refused)) | (Err(refused), Ok(_)) => refused,
        other => panic!("not exactly one: {other:?}"),
    }
}

#[sqlx::test(migrations = false)]
async fn a_call_in_flight_counts_against_the_cap(pool: PgPool) {
    prepare(&pool).await;

    let narrow = "insert into geekofio.spending_cap (micros) values (ROOM)";
    let refused = one_of_two(&pool, ["boss", "worker"], narrow).await;

    assert!(matches!(refused, Refusal::NoRoomUnderCap), "{refused:?}");
}

#[sqlx::test(migrations = false)]
async fn a_call_in_flight_counts_against_the_balance(pool: PgPool) {
    prepare(&pool).await;

    // All but ROOM of what the worker holds goes back to its parent.
    let narrow = "
        insert into geekofio.ledger_transaction
            (kind, from_account_id, to_account_id, amount_micros, memo)
        select 'return', c.id, c.parent_id, c.balance_micros - ROOM, ''
          from geekofio.ledger_account c where c.agent_uid like '%\"worker\"'";
    let refused = one_of_two(&pool, ["worker", "worker"], narrow).await;

    assert!(matches!(refused, Refusal::NoRoomInBalance), "{refused:?}");
}

#[sqlx::test(migrations = false)]
async fn a_lost_reply_is_charged_the_bound(pool: PgPool) {
    prepare(&pool).await;
    let server = Server::start().await;
    let billing = billing(&pool, &server).await;
    server.answer(Answer::hang_up());
    let bound = bound(&server);

    let failed = billing.ask(&uid("worker"), ask_for()).await.unwrap_err();

    let Refusal::Failed {
        error,
        charged_micro_usd,
        record,
    } = failed
    else {
        panic!("{failed:?}");
    };
    assert_eq!(error, ModelError::ConnectionLostMayHaveBilled);
    assert_eq!(charged_micro_usd, u64::try_from(bound).unwrap());
    assert_eq!(record, Record::Settled(Settled::default()));
    assert_eq!(charges(&pool).await, (vec![bound], vec![bound]));
    assert_eq!(kept(&pool).await, (None, None, None));
}

#[sqlx::test(migrations = false)]
async fn a_call_that_was_turned_down_is_released(pool: PgPool) {
    prepare(&pool).await;
    let server = Server::start().await;
    let billing = billing(&pool, &server).await;
    server.answer(Answer::error(400));

    let failed = billing.ask(&uid("worker"), ask_for()).await.unwrap_err();

    assert!(
        matches!(
            failed,
            Refusal::Failed {
                charged_micro_usd: 0,
                record: Record::Settled(_),
                ..
            }
        ),
        "{failed:?}"
    );
    assert_eq!(charges(&pool).await, (vec![0], vec![]));
    assert_eq!(spent(&pool).await, 0);
    assert_eq!(reservation::open(&pool, 10).await.unwrap(), []);
}

#[sqlx::test(migrations = false)]
async fn a_reply_that_cannot_be_used_is_charged_what_it_cost(pool: PgPool) {
    prepare(&pool).await;
    let server = Server::start().await;
    let billing = billing(&pool, &server).await;
    let mut unfinished = reply(MODEL, usage(10, 2));
    unfinished["stop_reason"] = json!(null);
    server.answer(Answer::ok(&unfinished));

    let failed = billing.ask(&uid("worker"), ask_for()).await.unwrap_err();

    assert!(
        matches!(
            failed,
            Refusal::Failed {
                error: ModelError::Unusable { .. },
                charged_micro_usd: 2,
                ..
            }
        ),
        "{failed:?}"
    );
    assert_eq!(charges(&pool).await, (vec![SMALL], vec![SMALL]));
    assert_eq!(kept(&pool).await, (None, Some(10), Some(2)));
}

#[sqlx::test(migrations = false)]
async fn a_reply_above_its_reservation_is_charged_in_full(pool: PgPool) {
    prepare(&pool).await;
    let server = Server::start().await;
    let billing = billing(&pool, &server).await;
    server.answer(Answer::ok(&reply(MODEL, usage(10_000_000, 2))));
    let bound = bound(&server);
    cap(&pool, bound).await;

    let answer = billing.ask(&uid("worker"), ask_for()).await.unwrap();

    let charged = i64::try_from(answer.charged_micro_usd).unwrap();
    assert!(charged > bound, "{charged} {bound}");
    let past = Settled {
        over_reservation: true,
        over_cap: true,
        over_balance: false,
    };
    assert_eq!(answer.record, Record::Settled(past));
    assert_eq!(charges(&pool).await, (vec![charged], vec![charged]));
    assert_eq!(spent(&pool).await, charged);
}

/// A name the ledger would not take must not lose the charge with it.
#[sqlx::test(migrations = false)]
async fn a_model_name_that_is_not_one_is_left_out(pool: PgPool) {
    prepare(&pool).await;
    let server = Server::start().await;
    let billing = billing(&pool, &server).await;
    let longest = "m".repeat(100);
    let long = "m".repeat(101);
    let odd = "a name".to_owned();
    let dotted = "claude-x.1_2".to_owned();
    for name in [&longest, &long, &odd, &dotted] {
        server.answer(Answer::ok(&reply(name, usage(1, 1))));
        billing.ask(&uid("worker"), ask_for()).await.unwrap();
    }

    let names: Vec<Option<String>> =
        sqlx::query_scalar("select model from geekofio.model_settlement order by reservation_id")
            .fetch_all(&pool)
            .await
            .unwrap();

    assert_eq!(names, [Some(longest), None, None, Some(dotted)]);
}
