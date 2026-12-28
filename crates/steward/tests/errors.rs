//! Text the database puts in an error is escaped like any other it holds.

mod common;

use common::*;
use geekofio_steward::Output;
use sqlx::{AssertSqlSafe, PgPool};

/// Clears the screen and reverses what follows.
const HOSTILE: &str = "\u{1b}[2J\u{202e}";
const ESCAPED: &str = r"\u{1b}[2J\u{202e}";

async fn execute(pool: &PgPool, sql: String) {
    sqlx::raw_sql(AssertSqlSafe(sql))
        .execute(pool)
        .await
        .unwrap();
}

fn assert_escaped(output: &Output) {
    let printed = format!("{}{}", output.out, output.err);
    assert!(!printed.contains(['\u{1b}', '\u{202e}']), "{printed:?}");
    assert!(printed.contains(ESCAPED), "{printed:?}");
}

async fn raising(pool: &PgPool) {
    let sql = format!(
        "create function public.hostile() returns boolean language plpgsql volatile as
           $$ begin raise exception using message = '{HOSTILE}'; end $$"
    );
    execute(pool, sql).await;
}

#[sqlx::test(migrations = false)]
async fn a_servers_message_about_a_write_is_escaped(pool: PgPool) {
    migrate(&pool).await;
    plant(
        &pool,
        "steward_check_in",
        &format!("raise exception using message = '{HOSTILE}';"),
    )
    .await;
    assert_escaped(&tool(&pool, &["stop", "--yes"]).await);
}

#[sqlx::test(migrations = false)]
async fn a_servers_message_about_the_lease_is_escaped(pool: PgPool) {
    migrate(&pool).await;
    raising(&pool).await;
    execute(
        &pool,
        "alter table geekofio.steward_check_in rename to real_check_in;
         create view geekofio.steward_check_in as
             select * from geekofio.real_check_in
             union all select 1, now(), now() where public.hostile();
         grant select on geekofio.steward_check_in to geekofio_steward"
            .to_owned(),
    )
    .await;
    for line in [&["status"][..], &["check-in", "--for", "1d"]] {
        assert_escaped(&tool(&pool, line).await);
    }
}

/// A type whose name is hostile, which an error about a column of it quotes.
async fn hostile_type(pool: &PgPool) -> String {
    let name = format!("public.\"t{HOSTILE}\"");
    execute(pool, format!("create type {name} as enum ('b')")).await;
    name
}

#[sqlx::test(migrations = false)]
async fn why_a_request_is_unreadable_is_escaped(pool: PgPool) {
    migrate(&pool).await;
    let name = hostile_type(&pool).await;
    execute(
        &pool,
        format!(
            "insert into geekofio.approval_request
                 (expires_at, chain, action, resource, context, digest)
             values (now() + interval '1 day', '{{a}}', 'b', 'c', '{{}}',
                     decode(repeat('00', 32), 'hex'));
             alter table geekofio.approval_request
                 alter column action type {name} using action::{name}"
        ),
    )
    .await;
    let output = tool(&pool, &["pending"]).await;
    assert!(output.out.contains("UNREADABLE"), "{output:?}");
    assert_escaped(&output);
}

#[sqlx::test(migrations = false)]
async fn an_error_of_the_drivers_own_is_escaped(pool: PgPool) {
    migrate(&pool).await;
    let name = hostile_type(&pool).await;
    execute(
        &pool,
        format!(
            "alter table geekofio.agent rename to real_agent;
             create view geekofio.agent as
                 select 1::int8 as id, null::int8 as parent_id, 'a' as uid,
                        'b'::{name} as orchestrator, now() as expires_at;
             grant select on geekofio.agent to geekofio_steward"
        ),
    )
    .await;
    assert_escaped(&tool(&pool, &["agents"]).await);
}
