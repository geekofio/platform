//! The shape of a transaction and the routes money may take, attacked with raw SQL.

#[path = "common/ledger.rs"]
mod books;
mod common;

use books::*;
use common::code;
use sqlx::PgPool;
use sqlx::postgres::PgDatabaseError;

/// The role that records each kind, and one route it may take once `root` holds money.
const HAPPY: [(&str, &str, &str, bool); 5] = [
    ("fund", "funding", "root", true),
    ("delegate", "root", "a", false),
    ("return", "a", "root", false),
    ("cost", "root", "cost", false),
    ("simulated_pay", "root", "simulated_pay", false),
];

#[sqlx::test(migrations = false)]
async fn each_kind_moves_exactly_its_amount(pool: PgPool) {
    let books = funded(pool).await;

    for (kind, from, to, steward) in HAPPY {
        let role = if steward {
            &books.steward
        } else {
            &books.gateway
        };
        let before = (held(&books.owner, from).await, held(&books.owner, to).await);

        ok(role, insert(kind, from, to, "1")).await;

        let after = (held(&books.owner, from).await, held(&books.owner, to).await);
        assert_eq!(after, (before.0 - 1, before.1 + 1), "{kind}");
    }
    assert_eq!(assert_balanced(&books.owner).await, 6);
}

#[sqlx::test(migrations = false)]
async fn a_transaction_missing_a_side_or_an_amount_cannot_commit(pool: PgPool) {
    let books = funded(pool).await;
    let root = id("root");
    let cost = id("cost");

    for (kind, from, to, steward) in HAPPY {
        let role = if steward {
            &books.steward
        } else {
            &books.gateway
        };
        for columns in [
            format!("(kind, memo) values ('{kind}', '')"),
            format!(
                "(kind, from_account_id, amount_micros, memo) values ('{kind}', {}, 1, '')",
                id(from)
            ),
            format!(
                "(kind, to_account_id, amount_micros, memo) values ('{kind}', {}, 1, '')",
                id(to)
            ),
        ] {
            let sql = format!("insert into geekofio.ledger_transaction {columns}");
            // The route is judged first, and a missing account is on no route.
            refused(role, sql, CHECK_VIOLATION, Some(ROUTE)).await;
        }
    }
    let no_amount = format!(
        "insert into geekofio.ledger_transaction (kind, from_account_id, to_account_id, memo)
         values ('cost', {root}, {cost}, '')"
    );
    refused(&books.gateway, no_amount, NOT_NULL_VIOLATION, None).await;

    ok(&books.gateway, insert("cost", "root", "cost", "1")).await;
    assert_eq!(assert_balanced(&books.owner).await, 2);
}

#[sqlx::test(migrations = false)]
async fn amounts_below_one_millionth_are_refused(pool: PgPool) {
    let books = funded(pool).await;

    for (kind, from, to, steward) in HAPPY {
        let role = if steward {
            &books.steward
        } else {
            &books.gateway
        };
        for amount in ["0", "-1", "-9223372036854775808"] {
            refused(
                role,
                insert(kind, from, to, amount),
                CHECK_VIOLATION,
                Some("ledger_transaction_amount_positive"),
            )
            .await;
        }
    }
    assert_eq!(assert_balanced(&books.owner).await, 1);
    ok(&books.gateway, insert("cost", "root", "cost", "1")).await;
}

#[sqlx::test(migrations = false)]
async fn the_edges_of_bigint_error_and_do_not_wrap(pool: PgPool) {
    let books = tree(pool).await;
    let max = "9223372036854775807";
    let fund = |amount| insert("fund", "funding", "root", amount);

    ok(&books.steward, fund(max)).await;
    // The agent is full.
    refused(&books.steward, fund("1"), OUT_OF_RANGE, None).await;
    ok(&books.gateway, insert("cost", "root", "cost", max)).await;
    // The funding source can reach -2^63 and no further, and the cost sink 2^63 - 1.
    refused(&books.steward, fund("2"), OUT_OF_RANGE, None).await;
    ok(&books.steward, fund("1")).await;
    refused(&books.steward, fund("1"), OUT_OF_RANGE, None).await;
    refused(
        &books.steward,
        fund("9223372036854775808"),
        OUT_OF_RANGE,
        None,
    )
    .await;
    // The month is as full as the sink, so the owner empties it to reach the balances.
    ok(
        &books.owner,
        "update geekofio.spending_total set total_micros = 0",
    )
    .await;
    let over = insert("cost", "root", "cost", "1");
    let error = execute(&books.gateway, over).await.unwrap_err();
    assert_eq!(code(&error).as_deref(), Some(OUT_OF_RANGE), "{error}");
    let raised_in = error
        .as_database_error()
        .and_then(|e| e.try_downcast_ref::<PgDatabaseError>())
        .and_then(PgDatabaseError::r#where)
        .unwrap();
    assert!(raised_in.contains("ledger_apply()"), "{raised_in}");

    assert_eq!(held(&books.owner, "funding").await, i64::MIN);
    assert_eq!(held(&books.owner, "root").await, 1);
    assert_eq!(held(&books.owner, "cost").await, i64::MAX);
}

#[sqlx::test(migrations = false)]
async fn only_these_routes_exist(pool: PgPool) {
    let books = tree(pool).await;
    // Every account holds money, so no refusal below can come from an empty one.
    for (root, amount) in [("root", 100), ("other", 100)] {
        ok(
            &books.steward,
            insert("fund", "funding", root, &amount.to_string()),
        )
        .await;
    }
    for (from, to, amount) in [("root", "a", "30"), ("a", "b", "10"), ("root", "c", "20")] {
        ok(&books.gateway, insert("delegate", from, to, amount)).await;
    }
    ok(&books.gateway, insert("cost", "root", "cost", "5")).await;
    ok(
        &books.gateway,
        insert("simulated_pay", "root", "simulated_pay", "5"),
    )
    .await;

    let mut routes = vec![
        ("fund", "funding", "root"),
        ("fund", "funding", "other"),
        ("delegate", "root", "a"),
        ("delegate", "a", "b"),
        ("delegate", "root", "c"),
        ("return", "a", "root"),
        ("return", "b", "a"),
        ("return", "c", "root"),
        // The owner's alone, at a month's end.
        ("return", "root", "funding"),
        ("return", "other", "funding"),
    ];
    for agent in AGENTS {
        routes.push(("cost", agent, "cost"));
        routes.push(("simulated_pay", agent, "simulated_pay"));
    }

    let names: Vec<_> = AGENTS.into_iter().chain(SYSTEM).collect();
    let mut taken = 0;
    for (kind, ..) in HAPPY {
        for &from in &names {
            for &to in &names {
                // The owner passes the role check, so only the route can refuse.
                let sql = insert(kind, from, to, "1");
                if routes.contains(&(kind, from, to)) {
                    let mut transaction = books.owner.begin().await.unwrap();
                    sqlx::raw_sql(sqlx::AssertSqlSafe(sql.clone()))
                        .execute(&mut *transaction)
                        .await
                        .expect(&sql);
                    transaction.rollback().await.unwrap();
                    taken += 1;
                } else {
                    refused(&books.owner, sql, CHECK_VIOLATION, Some(ROUTE)).await;
                }
            }
        }
    }
    assert_eq!(taken, routes.len());
}

#[sqlx::test(migrations = false)]
async fn an_account_that_does_not_exist_takes_and_gives_nothing(pool: PgPool) {
    let books = funded(pool).await;

    for (kind, from, to, steward) in HAPPY {
        let role = if steward {
            &books.steward
        } else {
            &books.gateway
        };
        for (from, to) in [("999".to_owned(), id(to)), (id(from), "999".to_owned())] {
            let sql = format!(
                "insert into geekofio.ledger_transaction
                     (kind, from_account_id, to_account_id, amount_micros, memo)
                 values ('{kind}', {from}, {to}, 1, '')"
            );
            refused(role, sql, CHECK_VIOLATION, Some(ROUTE)).await;
        }
    }
    ok(&books.gateway, insert("cost", "root", "cost", "1")).await;
}

#[sqlx::test(migrations = false)]
async fn an_unknown_kind_or_a_long_memo_is_refused(pool: PgPool) {
    let books = funded(pool).await;

    // No route knows the kind, and the constraint stands behind the trigger.
    let refund = insert("refund", "root", "cost", "1");
    refused(&books.gateway, refund.clone(), CHECK_VIOLATION, Some(ROUTE)).await;
    let memo = |length| {
        insert("cost", "root", "cost", "1").replace("'raw'", &format!("repeat('x', {length})"))
    };
    refused(
        &books.gateway,
        memo(201),
        CHECK_VIOLATION,
        Some("ledger_transaction_memo_short"),
    )
    .await;
    ok(&books.gateway, memo(200)).await;

    ok(
        &books.owner,
        "alter table geekofio.ledger_transaction disable trigger all",
    )
    .await;
    refused(
        &books.owner,
        refund,
        CHECK_VIOLATION,
        Some("ledger_transaction_kind"),
    )
    .await;
    refused(
        &books.owner,
        insert("cost", "root", "root", "1"),
        CHECK_VIOLATION,
        Some("ledger_transaction_two_accounts"),
    )
    .await;
}

#[sqlx::test(migrations = false)]
async fn a_time_that_is_not_finite_is_refused(pool: PgPool) {
    let books = funded(pool).await;
    let at = |time: &str| {
        insert("delegate", "root", "a", "1")
            .replace("memo)", "memo, recorded_at)")
            .replace("'raw')", &format!("'raw', '{time}')"))
    };

    for time in ["infinity", "-infinity"] {
        refused(
            &books.owner,
            at(time),
            CHECK_VIOLATION,
            Some("ledger_transaction_recorded_at_finite"),
        )
        .await;
    }
    ok(&books.owner, at("2000-01-01")).await;
}

#[sqlx::test(migrations = false)]
async fn nothing_real_can_be_recorded(pool: PgPool) {
    let books = funded(pool).await;
    let real = |simulated: &str| {
        insert("cost", "root", "cost", "1")
            .replace("memo)", "memo, simulated)")
            .replace("'raw')", &format!("'raw', {simulated})"))
    };
    let account = |simulated: &str| {
        format!(
            "insert into geekofio.ledger_account (agent_uid, simulated) values ('real', {simulated})"
        )
    };

    for role in [&books.gateway, &books.steward] {
        denied(role, real("false")).await;
        denied(role, account("false")).await;
    }
    unopened(
        &books.owner,
        "insert into geekofio.agent (uid, expires_at, kind_id)
         select 'real', now() + interval '1 day', k.id from geekofio.agent_kind k",
    )
    .await;
    for (sql, constraint) in [
        (real("false"), "ledger_transaction_simulated"),
        (account("false"), "ledger_account_simulated"),
    ] {
        refused(&books.owner, sql, CHECK_VIOLATION, Some(constraint)).await;
    }
    for sql in [real("null"), account("null")] {
        refused(&books.owner, sql, NOT_NULL_VIOLATION, None).await;
    }
    ok(&books.owner, real("true")).await;
    ok(&books.owner, account("true")).await;
}

#[sqlx::test(migrations = false)]
async fn accounts_form_a_tree_of_agents(pool: PgPool) {
    let books = tree(pool).await;
    unopened(
        &books.owner,
        "insert into geekofio.agent (uid, parent_id, expires_at, kind_id)
         select 'x', id, expires_at, kind_id from geekofio.agent where uid = 'c'",
    )
    .await;
    let under = |uid: &str, parent: &str| {
        format!(
            "insert into geekofio.ledger_account (agent_uid, parent_id) values ('{uid}', {parent})"
        )
    };

    for system in SYSTEM {
        refused(
            &books.owner,
            under("x", &id(system)),
            FOREIGN_KEY_VIOLATION,
            Some("ledger_account_parent_is_an_agent"),
        )
        .await;
    }
    refused(
        &books.owner,
        under("x", "999"),
        CHECK_VIOLATION,
        Some("ledger_account_parent_is_older"),
    )
    .await;
    // An account that is its own parent, then a pair that are each other's.
    let next: i64 = sqlx::query_scalar("select last_value + 1 from geekofio.ledger_account_id_seq")
        .fetch_one(&books.owner)
        .await
        .unwrap();
    refused(
        &books.owner,
        under("x", &next.to_string()),
        CHECK_VIOLATION,
        Some("ledger_account_parent_is_older"),
    )
    .await;
    let cycle = format!(
        "insert into geekofio.ledger_account (agent_uid, parent_id) values ('x', {}), ('y', {})",
        next + 2,
        next + 1
    );
    refused(
        &books.owner,
        cycle,
        CHECK_VIOLATION,
        Some("ledger_account_parent_is_older"),
    )
    .await;

    for (sql, constraint) in [
        (under("a", "null"), "ledger_account_one_per_agent"),
        (under("a", &id("c")), "ledger_account_one_per_agent"),
    ] {
        refused(&books.owner, sql, UNIQUE_VIOLATION, Some(constraint)).await;
    }
    refused(
        &books.owner,
        under("", "null"),
        CHECK_VIOLATION,
        Some("ledger_account_agent_uid"),
    )
    .await;
    ok(&books.owner, under("x", &id("c"))).await;
}

#[sqlx::test(migrations = false)]
async fn there_is_one_account_of_each_system_kind(pool: PgPool) {
    let books = tree(pool).await;
    let account = |columns: &str, values: &str| {
        format!("insert into geekofio.ledger_account ({columns}) values ({values})")
    };

    for system in SYSTEM {
        refused(
            &books.owner,
            account("kind", &format!("'{system}'")),
            UNIQUE_VIOLATION,
            Some("ledger_account_one_per_system_kind"),
        )
        .await;
    }
    for (sql, constraint) in [
        (account("kind", "'bank'"), "ledger_account_kind"),
        (account("kind", "'agent'"), "ledger_account_agent_uid"),
        (
            account("kind, agent_uid", "'cost', 'x'"),
            "ledger_account_agent_uid",
        ),
        (
            account("kind, parent_id", &format!("'cost', {}", id("root"))),
            "ledger_account_only_agents_have_parents",
        ),
    ] {
        refused(&books.owner, sql, CHECK_VIOLATION, Some(constraint)).await;
    }
}
