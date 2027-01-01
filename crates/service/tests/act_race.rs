//! What changes between the gateway's looks at a record, and a commit whose answer is lost.

mod common;

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use common::act::*;
use common::*;
use geekofio_audit::ReasonCode;
use geekofio_service::{Acted, Call};
use sqlx::PgPool;
use sqlx::postgres::{PgPoolOptions, PgSslMode};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

const BIG: i64 = THRESHOLD + 100;

/// Approves a held create, and changes the queue by `change` once the retry has seen it stand
/// approved and before the retry claims it.
async fn assert_overtaken_claim(pool: PgPool, change: &str, why: Option<&str>) {
    let world = World::new(pool).await;
    let request = waiting(act(&world, "lead", "k", create("new", BIG)).await);
    world.answer(request, true).await;
    // The retry reads the lease after it reads the queue.
    let mut held = world
        .hold_table("steward_check_in", "access exclusive")
        .await;

    let (acted, ()) = tokio::join!(act(&world, "lead", "k", create("new", BIG)), async {
        world.until_waiting(1, "steward_check_in").await;
        let change = change.replace("$id", &request.0.to_string());
        sqlx::raw_sql(sqlx::AssertSqlSafe(change))
            .execute(&mut *held)
            .await
            .unwrap();
        held.commit().await.unwrap();
    });

    assert_eq!(movements(&world).await, 0);
    match why {
        None => assert_eq!(acted, Acted::Held(request)),
        Some(why) => {
            assert_eq!(refusal(acted), ReasonCode::Unclaimed);
            let detail = format!("request {}: {why}", request.0);
            assert_eq!(world.last().await.detail(), detail);
            assert!(retired(&world, "new").await);
        }
    }
}

#[sqlx::test(migrations = false)]
async fn an_approval_that_expires_before_its_claim_ends_the_action(pool: PgPool) {
    let change = "update geekofio.approval_request
        set requested_at = now() - interval '2 days', expires_at = now() - interval '1 second'
        where id = $id";
    assert_overtaken_claim(pool, change, Some("expired")).await;
}

#[sqlx::test(migrations = false)]
async fn an_approval_used_before_its_claim_ends_the_action(pool: PgPool) {
    let change = "insert into geekofio.approval_use (request_id) values ($id)";
    assert_overtaken_claim(pool, change, Some("already used")).await;
}

#[sqlx::test(migrations = false)]
async fn a_stop_before_the_claim_ends_the_action(pool: PgPool) {
    let change = "insert into geekofio.steward_stop default values;
        insert into geekofio.kept_text (body) values ('reviewed');
        insert into geekofio.steward_resume (stop_id, stops_reviewed, text_id, fingerprint)
            select (select max(id) from geekofio.steward_stop),
                (select count(*) from geekofio.steward_stop), max(id), sha256('reviewed')
              from geekofio.kept_text;
        insert into geekofio.steward_check_in (expires_at)
            values (clock_timestamp() + interval '1 day')";
    assert_overtaken_claim(pool, change, Some("ended by a stop")).await;
}

#[sqlx::test(migrations = false)]
async fn a_decision_turned_to_refused_before_the_claim_ends_the_action(pool: PgPool) {
    let change = "alter table geekofio.approval_decision disable trigger user;
        update geekofio.approval_decision set approved = false where request_id = $id";
    assert_overtaken_claim(pool, change, Some("refused")).await;
}

#[sqlx::test(migrations = false)]
async fn a_decision_gone_before_the_claim_leaves_the_action_held(pool: PgPool) {
    let change = "alter table geekofio.approval_decision disable trigger user;
        delete from geekofio.approval_decision where request_id = $id";
    assert_overtaken_claim(pool, change, None).await;
}

/// Passes one connection on to the database. It cuts it in place of the answer to the commit
/// that brings `commits` to zero.
async fn pass_on(mut client: TcpStream, database: (String, u16), commits: Arc<AtomicUsize>) {
    let mut server = TcpStream::connect(database).await.unwrap();
    let (mut asked, mut answered) = ([0; 8192], [0; 8192]);
    loop {
        tokio::select! {
            read = client.read(&mut asked) => {
                let Ok(length @ 1..) = read else { return };
                let sent = &asked[..length];
                server.write_all(sent).await.unwrap();
                let commit = sent.windows(7).any(|bytes| bytes == b"COMMIT\0");
                let cut = commit
                    && commits.try_update(Ordering::SeqCst, Ordering::SeqCst, |left| {
                        left.checked_sub(1)
                    }) == Ok(1);
                if cut {
                    // The answer says that the commit is made.
                    let _ = server.read(&mut answered).await;
                    return;
                }
            }
            read = server.read(&mut answered) => {
                let Ok(length @ 1..) = read else { return };
                if client.write_all(&answered[..length]).await.is_err() {
                    return;
                }
            }
        }
    }
}

#[sqlx::test(migrations = false)]
async fn a_commit_whose_answer_is_lost_is_read_back(pool: PgPool) {
    let world = World::new(pool).await;
    let options = world.owner.connect_options();
    let database = (options.get_host().to_owned(), options.get_port());
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let commits = Arc::new(AtomicUsize::new(0));
    let counted = commits.clone();
    tokio::spawn(async move {
        while let Ok((client, _)) = listener.accept().await {
            tokio::spawn(pass_on(client, database.clone(), counted.clone()));
        }
    });
    let options = options
        .as_ref()
        .clone()
        .host("127.0.0.1")
        .port(port)
        .ssl_mode(PgSslMode::Disable);
    let proxied = PgPoolOptions::new()
        .max_connections(2)
        .after_connect(|connection, _| {
            Box::pin(async move {
                sqlx::raw_sql("set role geekofio_gateway")
                    .execute(connection)
                    .await?;
                Ok(())
            })
        })
        .connect_with(options)
        .await
        .unwrap();
    let gateway = gateway_over(proxied);
    let call: Call = fund("worker", 40);

    // The first commit records the key, the second is the expiry sweep's and the third makes
    // the effect.
    commits.store(3, Ordering::SeqCst);
    let acted = act_on(&gateway, "lead", "k", call.clone()).await;

    assert_eq!(commits.load(Ordering::SeqCst), 0, "no commit was cut");
    let sequence = done(acted);
    assert_eq!(world.holds("worker").await, WORKER_HOLDS + 40);
    assert_logged_before_and_after(&world, sequence).await;
}
