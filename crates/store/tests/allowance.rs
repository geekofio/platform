//! Every budget is a monthly allowance: what a new month, a lowered allowance and a lowered cap
//! leave each agent.

#[path = "common/allowance.rs"]
mod allowances;
#[path = "common/ledger.rs"]
mod books;
mod common;
#[path = "common/reservation.rs"]
mod holds;

use allowances::*;
use books::*;
use common::audit::append;
use geekofio_store::agents;
use geekofio_store::ledger::{self, LedgerError};
use geekofio_store::reservation;
use holds::{charge, reserve, settle};
use sqlx::PgPool;

/// One root and three under it, made in an order that their names do not sort in.
const TEAM: [(&str, Option<&str>); 4] = [
    ("boss", None),
    ("zed", Some("boss")),
    ("mid", Some("boss")),
    ("abe", Some("boss")),
];

/// `boss` has 100 a month and each of the three under it 40, and it is February.
async fn february(pool: PgPool) -> Books {
    let books = company(pool, 1000, &TEAM).await;
    top(&books, "boss", 100).await;
    for agent in ["zed", "mid", "abe"] {
        under(&books, agent, 40).await;
    }
    at(&books, FEBRUARY).await;
    books
}

fn uid(name: &str) -> geekofio_gateway::cedar_policy::EntityUid {
    format!(r#"Geekofio::Agent::"{name}""#).parse().unwrap()
}

/// As `company`, with uids the registry takes for retirement.
async fn named(pool: PgPool, limit: i64) -> Books {
    let boss = r#"Geekofio::Agent::"boss""#;
    let other = r#"Geekofio::Agent::"other""#;
    let lead = r#"Geekofio::Agent::"lead""#;
    let team = [(boss, None), (other, None), (lead, Some(boss))];
    company(pool, limit, &team).await
}

const BOSS: &str = r#"Geekofio::Agent::"boss""#;
const OTHER: &str = r#"Geekofio::Agent::"other""#;
const LEAD: &str = r#"Geekofio::Agent::"lead""#;

#[sqlx::test(migrations = false)]
async fn unspent_room_does_not_carry_over(pool: PgPool) {
    let books = company(pool, 1000, &[("boss", None)]).await;
    top(&books, "boss", 100).await;
    spend(&books, "boss", 30).await.unwrap();
    assert_eq!(free(&books, ["boss"]).await, [70]);

    at(&books, FEBRUARY).await;
    roll(&books).await;

    assert_eq!(free(&books, ["boss", "funding"]).await, [100, -130]);
    assert_balanced(&books.owner).await;
}

#[sqlx::test(migrations = false)]
async fn the_first_write_of_a_month_renews_every_allowance(pool: PgPool) {
    let books = company(pool, 1000, &TEAM).await;
    top(&books, "boss", 100).await;
    under(&books, "zed", 40).await;
    at(&books, FEBRUARY).await;

    spend(&books, "zed", 5).await.unwrap();
    assert_eq!(free(&books, ["boss", "zed"]).await, [60, 35]);

    // A second write of the month makes nothing again.
    let before = rows(&books).await;
    roll(&books).await;
    spend(&books, "zed", 5).await.unwrap();
    assert_eq!(rows(&books).await, before + 1);

    at(&books, MARCH).await;
    reserve(&books.gateway, "zed", 40).await.unwrap();
    assert_eq!(free(&books, ["boss", "zed"]).await, [60, 0]);
}

#[sqlx::test(migrations = false)]
async fn a_shortfall_covers_the_first_created_first(pool: PgPool) {
    let books = february(pool).await;
    roll(&books).await;
    assert_eq!(
        free(&books, ["boss", "zed", "mid", "abe"]).await,
        [0, 40, 40, 20]
    );

    // Lowering applies at once.
    top(&books, "boss", 50).await;
    assert_eq!(
        free(&books, ["boss", "zed", "mid", "abe"]).await,
        [0, 40, 10, 0]
    );

    top(&books, "boss", 0).await;
    assert_eq!(free(&books, ["boss", "zed", "mid", "abe"]).await, [0; 4]);
    assert_eq!(free(&books, ["funding"]).await, [0]);
    assert_balanced(&books.owner).await;
}

#[sqlx::test(migrations = false)]
async fn an_agent_left_out_is_refused_and_not_retired(pool: PgPool) {
    let books = february(pool).await;
    top(&books, "boss", 40).await;

    assert_overdraws(spend(&books, "mid", 1).await);
    assert_eq!(free(&books, ["zed", "mid", "abe"]).await, [40, 0, 0]);
    assert_eq!(retired(&books).await, 0);

    top(&books, "boss", 90).await;
    assert_eq!(free(&books, ["zed", "mid", "abe"]).await, [40, 40, 10]);
    spend(&books, "mid", 1).await.unwrap();
}

#[sqlx::test(migrations = false)]
async fn what_the_parent_has_spent_comes_off_before_its_subordinates(pool: PgPool) {
    let books = company(pool, 1000, &TEAM).await;
    top(&books, "boss", 100).await;
    spend(&books, "boss", 30).await.unwrap();
    for agent in ["zed", "mid"] {
        under(&books, agent, 60).await;
    }

    top(&books, "boss", 100).await;

    assert_eq!(free(&books, ["boss", "zed", "mid"]).await, [0, 60, 10]);
}

#[sqlx::test(migrations = false)]
async fn what_a_subordinate_has_spent_is_not_given_again(pool: PgPool) {
    let books = february(pool).await;
    spend(&books, "zed", 25).await.unwrap();
    spend(&books, "abe", 20).await.unwrap();

    top(&books, "boss", 100).await;

    // 45 is spent, zed has 15 of its 40 left, and mid and abe share the remaining 40.
    assert_eq!(
        free(&books, ["boss", "zed", "mid", "abe"]).await,
        [0, 15, 40, 0]
    );
}

#[sqlx::test(migrations = false)]
async fn simulated_pay_is_spent_like_a_cost(pool: PgPool) {
    let books = company(pool, 1000, &[("boss", None)]).await;
    // Its time is the built-in clock's, which the fake one does not move.
    at(&books, "2001-01-01 00:00:00+00").await;
    ok(
        &books.owner,
        "update geekofio.spending_total set rolled = '2001-01-01+00'",
    )
    .await;
    top(&books, "boss", 100).await;
    ledger::record_simulated_pay(&books.gateway, "boss", micros(30), "", None)
        .await
        .unwrap();

    top(&books, "boss", 100).await;

    assert_eq!(free(&books, ["boss"]).await, [70]);
}

#[sqlx::test(migrations = false)]
async fn top_level_allowances_cannot_pass_the_cap(pool: PgPool) {
    let books = company(pool, 100, &[("boss", None), ("other", None)]).await;
    top(&books, "boss", 60).await;
    top(&books, "other", 40).await;
    let before = rows(&books).await;

    for (agent, monthly) in [("other", 41), ("boss", 61)] {
        let raised = ledger::set_allowance(&books.steward, agent, monthly).await;
        assert!(
            matches!(raised, Err(LedgerError::AllowanceOverCap)),
            "{raised:?}"
        );
    }
    assert_eq!(rows(&books).await, before);
    assert_eq!(free(&books, ["boss", "other"]).await, [60, 40]);
}

#[sqlx::test(migrations = false)]
async fn what_another_line_has_spent_is_not_promised_again(pool: PgPool) {
    let books = company(pool, 100, &[("boss", None), ("other", None)]).await;
    top(&books, "boss", 100).await;
    spend(&books, "boss", 80).await.unwrap();
    top(&books, "boss", 0).await;

    let over = ledger::set_allowance(&books.steward, "other", 21).await;

    assert!(
        matches!(over, Err(LedgerError::AllowanceOverCap)),
        "{over:?}"
    );
    top(&books, "other", 20).await;
    assert_eq!(free(&books, ["boss", "other"]).await, [0, 20]);
}

#[sqlx::test(migrations = false)]
async fn a_lowered_cap_covers_the_first_created_first(pool: PgPool) {
    let books = company(pool, 100, &[("zed", None), ("abe", None)]).await;
    top(&books, "zed", 60).await;
    top(&books, "abe", 40).await;

    cap(&books, 70).await;
    assert_eq!(free(&books, ["zed", "abe"]).await, [60, 10]);

    // A lowering is taken though the allowances still pass the cap.
    top(&books, "abe", 30).await;
    at(&books, FEBRUARY).await;
    roll(&books).await;
    assert_eq!(free(&books, ["zed", "abe"]).await, [60, 10]);

    cap(&books, 0).await;
    assert_eq!(free(&books, ["zed", "abe", "funding"]).await, [0, 0, 0]);
}

#[sqlx::test(migrations = false)]
async fn with_no_cap_nothing_is_allowed_or_given(pool: PgPool) {
    common::migrate(&pool).await;
    common::any::seed(&pool).await;
    hire(&pool, "boss", None, "2200-01-01 00:00:00+00").await;
    let steward = common::session(&pool, AS_STEWARD).await;

    let set = ledger::set_allowance(&steward, "boss", 1).await;
    assert!(matches!(set, Err(LedgerError::NoCap)), "{set:?}");

    // A row that got past that check grants nothing.
    let trigger = "trigger agent_allowance_within_cap";
    let table = "alter table geekofio.agent_allowance";
    ok(&pool, format!("{table} disable {trigger}")).await;
    ok(&pool, allowance_of("boss", 5)).await;
    ok(&pool, format!("{table} enable always {trigger}")).await;
    assert_eq!(held(&pool, "boss").await, 0);
}

#[sqlx::test(migrations = false)]
async fn what_an_ended_line_spent_stays_off_the_cap(pool: PgPool) {
    let books = named(pool, 100).await;
    top(&books, BOSS, 60).await;
    under(&books, LEAD, 60).await;
    top(&books, BOSS, 60).await;
    spend(&books, LEAD, 50).await.unwrap();
    agents::retire(&books.steward, &uid("boss")).await.unwrap();

    let over = ledger::set_allowance(&books.steward, OTHER, 51).await;
    assert!(
        matches!(over, Err(LedgerError::AllowanceOverCap)),
        "{over:?}"
    );
    top(&books, OTHER, 50).await;

    assert_eq!(free(&books, [BOSS, LEAD, OTHER]).await, [0, 0, 50]);
    at(&books, FEBRUARY).await;
    top(&books, OTHER, 100).await;
    assert_eq!(free(&books, [BOSS, LEAD, OTHER]).await, [0, 0, 100]);
}

#[sqlx::test(migrations = false)]
async fn a_retired_or_expired_agent_is_given_nothing(pool: PgPool) {
    let books = named(pool, 1000).await;
    let brief = r#"Geekofio::Agent::"brief""#;
    hire(&books.owner, brief, None, "2100-01-20 00:00:00+00").await;
    top(&books, BOSS, 100).await;
    top(&books, brief, 10).await;
    under(&books, LEAD, 40).await;
    agents::retire(&books.gateway, &uid("lead")).await.unwrap();

    at(&books, FEBRUARY).await;
    roll(&books).await;

    assert_eq!(free(&books, [BOSS, LEAD, brief]).await, [100, 0, 0]);
}

#[sqlx::test(migrations = false)]
async fn an_open_reservation_stays_held_and_counted(pool: PgPool) {
    let books = named(pool, 105).await;
    top(&books, BOSS, 100).await;
    under(&books, LEAD, 40).await;
    top(&books, BOSS, 100).await;
    let call = reserve(&books.gateway, LEAD, 10).await.unwrap();
    agents::retire(&books.gateway, &uid("lead")).await.unwrap();
    assert_eq!(free(&books, [BOSS, LEAD]).await, [90, 0]);

    at(&books, FEBRUARY).await;
    roll(&books).await;
    // The 10 still held takes its share of the cap of 105.
    assert_eq!(free(&books, [BOSS, LEAD]).await, [95, 0]);
    holds::assert_over_cap(reserve(&books.gateway, BOSS, 96).await);

    // What January held and the call did not cost goes back to the cap, not into February.
    settle(&books.gateway, call, 4).await.unwrap();
    assert_eq!(free(&books, [BOSS, LEAD, "funding"]).await, [100, 0, -104]);
    assert_balanced(&books.owner).await;
}

#[sqlx::test(migrations = false)]
async fn a_reservation_held_over_a_month_is_paid_from_what_it_held(pool: PgPool) {
    let books = company(pool, 1000, &TEAM).await;
    top(&books, "boss", 100).await;
    under(&books, "zed", 40).await;
    top(&books, "boss", 100).await;
    let cheap = reserve(&books.gateway, "zed", 30).await.unwrap();
    at(&books, FEBRUARY).await;
    roll(&books).await;
    assert_eq!(free(&books, ["boss", "zed"]).await, [60, 40]);

    settle(&books.gateway, cheap, 10).await.unwrap();
    assert_eq!(
        free(&books, ["boss", "zed", "funding"]).await,
        [60, 40, -110]
    );

    let dear = reserve(&books.gateway, "zed", 30).await.unwrap();
    at(&books, MARCH).await;
    settle(&books.gateway, dear, 35).await.unwrap();
    assert_eq!(free(&books, ["boss", "zed"]).await, [60, 35]);

    // What the provider billed after the settlement is March's.
    reservation::record(&books.gateway, dear, &charge(38))
        .await
        .unwrap();
    top(&books, "boss", 100).await;
    assert_eq!(free(&books, ["boss", "zed"]).await, [60, 32]);
    assert_balanced(&books.owner).await;
}

#[sqlx::test(migrations = false)]
async fn with_no_allowance_a_late_settlement_takes_nothing_back(pool: PgPool) {
    let books = company(pool, 1000, &[("boss", None)]).await;
    roll(&books).await;
    ledger::fund(&books.owner, "boss", micros(100), "", None)
        .await
        .unwrap();
    let call = reserve(&books.gateway, "boss", 30).await.unwrap();
    at(&books, FEBRUARY).await;
    roll(&books).await;
    ledger::fund(&books.owner, "boss", micros(50), "", None)
        .await
        .unwrap();

    settle(&books.gateway, call, 10).await.unwrap();

    assert_eq!(free(&books, ["boss"]).await, [70]);
}

#[sqlx::test(migrations = false)]
async fn a_reservation_of_the_month_counts_when_allowances_are_made_again(pool: PgPool) {
    let books = company(pool, 1000, &[("boss", None)]).await;
    top(&books, "boss", 100).await;
    reserve(&books.gateway, "boss", 30).await.unwrap();

    top(&books, "boss", 100).await;

    assert_eq!(free(&books, ["boss"]).await, [70]);
}

#[sqlx::test(migrations = false)]
async fn a_roll_that_stops_part_way_leaves_nothing(pool: PgPool) {
    let books = february(pool).await;
    let before = (
        rows(&books).await,
        free(&books, ["boss", "zed", "mid"]).await,
    );
    // The third grant of February fails, after the sweep and two others.
    ok(
        &books.owner,
        format!(
            "create function public.stop() returns trigger language plpgsql as
               $$ begin
                 if new.memo = 'monthly allowance' and new.to_account_id = {} then
                   raise exception 'stopped part way';
                 end if;
                 return new;
               end $$;
             create trigger zzz before insert on geekofio.ledger_transaction
               for each row execute function public.stop()",
            id("mid")
        ),
    )
    .await;

    spend(&books, "boss", 1).await.unwrap_err();

    let after = (
        rows(&books).await,
        free(&books, ["boss", "zed", "mid"]).await,
    );
    assert_eq!(after, before);
    ok(
        &books.owner,
        "drop trigger zzz on geekofio.ledger_transaction",
    )
    .await;
    roll(&books).await;
    assert_eq!(free(&books, ["zed", "mid", "abe"]).await, [40, 40, 20]);
}

#[sqlx::test(migrations = false)]
async fn two_first_writes_at_once_roll_once(pool: PgPool) {
    let books = february(pool).await;
    let spenders = pool_of(&books.owner, AS_GATEWAY, 2).await;
    let mut holder = books.owner.begin().await.unwrap();
    sqlx::query("select from geekofio.spending_total for update")
        .execute(&mut *holder)
        .await
        .unwrap();

    let first = ledger::record_cost(&spenders, "zed", micros(1), "");
    let second = ledger::record_cost(&spenders, "mid", micros(1), "");
    let release = async {
        for _ in 0..500 {
            let waiting: i64 = sqlx::query_scalar(
                "select count(*) from pg_stat_activity
                  where datname = current_database() and wait_event_type = 'Lock'",
            )
            .fetch_one(&books.owner)
            .await
            .unwrap();
            if waiting == 2 {
                break;
            }
            ok(&books.owner, "select pg_sleep(0.01)").await;
        }
        holder.commit().await.unwrap();
    };
    let (first, second, ()) = tokio::join!(first, second, release);

    first.unwrap();
    second.unwrap();
    // January's one grant to the root, and February's four.
    assert_eq!(grants(&books, "boss").await, 2);
    assert_eq!(grants(&books, "zed").await, 1);
    assert_eq!(free(&books, ["zed", "mid", "abe"]).await, [39, 39, 20]);
}

/// Holds the month's total, and lets go once a write of the root's waits, with the month
/// turned.
async fn turn_while_waiting(books: &Books) -> Result<(), LedgerError> {
    let mut holder = books.owner.begin().await.unwrap();
    sqlx::query("select from geekofio.spending_total for update")
        .execute(&mut *holder)
        .await
        .unwrap();
    let write = spend(books, "boss", 1);
    let release = async {
        until_blocked(&books.owner).await;
        at(books, FEBRUARY).await;
        holder.commit().await.unwrap();
    };
    let (written, ()) = tokio::join!(write, release);
    written
}

#[sqlx::test(migrations = false)]
async fn a_write_that_waits_into_the_next_month_rolls_it(pool: PgPool) {
    let books = company(pool, 1000, &[("boss", None)]).await;
    top(&books, "boss", 100).await;
    spend(&books, "boss", 90).await.unwrap();

    turn_while_waiting(&books).await.unwrap();

    assert_eq!(free(&books, ["boss"]).await, [99]);
}

#[sqlx::test(migrations = false)]
async fn a_month_that_turns_while_the_registry_is_held_is_busy(pool: PgPool) {
    let books = company(pool, 1000, &[("boss", None)]).await;
    top(&books, "boss", 100).await;
    let mut registry = books.owner.begin().await.unwrap();
    sqlx::query("select pg_advisory_xact_lock(hashtextextended('geekofio.agent', 0))")
        .execute(&mut *registry)
        .await
        .unwrap();

    let written = turn_while_waiting(&books).await;

    assert!(matches!(written, Err(LedgerError::Busy)), "{written:?}");
    registry.commit().await.unwrap();
    assert_eq!(free(&books, ["boss"]).await, [100]);
}

#[sqlx::test(migrations = false)]
async fn a_clock_behind_the_month_made_refuses_what_is_not_yet_spent(pool: PgPool) {
    let books = company(pool, 1000, &[("boss", None)]).await;
    top(&books, "boss", 100).await;
    let call = reserve(&books.gateway, "boss", 10).await.unwrap();
    at(&books, FEBRUARY).await;
    roll(&books).await;
    at(&books, "2100-01-15 00:00:00+00").await;
    let before = rows(&books).await;

    let cost = spend(&books, "boss", 1).await;
    assert!(matches!(cost, Err(LedgerError::Time)), "{cost:?}");
    let held = reserve(&books.gateway, "boss", 1).await;
    assert!(
        matches!(
            held,
            Err(reservation::ReservationError::Ledger(LedgerError::Time))
        ),
        "{held:?}"
    );
    assert_eq!(rows(&books).await, before);
    // A lowered allowance takes effect at once, whatever the clock says.
    top(&books, "boss", 50).await;
    assert_eq!(free(&books, ["boss"]).await, [50]);
    cap(&books, 500).await;

    settle(&books.gateway, call, 4).await.unwrap();
}

#[sqlx::test(migrations = false)]
async fn an_allowance_table_that_cannot_be_read_refuses(pool: PgPool) {
    let books = february(pool).await;
    ok(
        &books.owner,
        "alter table geekofio.agent_allowance rename to agent_allowance_gone",
    )
    .await;
    let before = rows(&books).await;

    spend(&books, "boss", 1).await.unwrap_err();
    reserve(&books.gateway, "boss", 1).await.unwrap_err();
    ledger::roll_month(&books.gateway).await.unwrap_err();
    ledger::allowance(&books.gateway, "boss").await.unwrap_err();

    assert_eq!(rows(&books).await, before);
}

#[sqlx::test(migrations = false)]
async fn money_with_no_allowance_is_taken_back_with_the_month(pool: PgPool) {
    let books = company(pool, 1000, &[("boss", None), ("zed", Some("boss"))]).await;
    ledger::fund(&books.owner, "boss", micros(100), "", None)
        .await
        .unwrap();
    ledger::delegate(&books.gateway, "boss", "zed", micros(40), "", None)
        .await
        .unwrap();

    at(&books, FEBRUARY).await;

    assert_overdraws(spend(&books, "zed", 1).await);
    roll(&books).await;
    assert_eq!(free(&books, ["boss", "zed", "funding"]).await, [0, 0, 0]);
}

#[sqlx::test(migrations = false)]
async fn each_role_sets_only_its_own_and_no_row_changes(pool: PgPool) {
    let books = company(pool, 1000, &TEAM).await;
    top(&books, "boss", 100).await;

    let by_gateway = ledger::set_allowance(&books.gateway, "boss", 1000).await;
    let by_steward = ledger::set_allowance(&books.steward, "zed", 1).await;
    for refused in [by_gateway, by_steward] {
        let Err(LedgerError::Database(error)) = &refused else {
            panic!("{refused:?}");
        };
        assert_eq!(
            error.as_database_error().and_then(|e| e.constraint()),
            Some("agent_allowance_by_its_role")
        );
    }
    // A role holder stops the system, and reaches nothing here.
    let holder = common::session(&books.owner, "set role geekofio_role_holder").await;
    for sql in [
        "select from geekofio.agent_allowance",
        "insert into geekofio.agent_allowance (agent_id, monthly_micros) values (1, 1)",
        "select * from geekofio.agent_allowance_top()",
        "select geekofio.month_roll()",
        "select rolled from geekofio.spending_total",
    ] {
        denied(&holder, sql).await;
    }
    // Only the owner returns a top-level agent's money to the funding source.
    for role in [&books.gateway, &books.steward] {
        let back = insert("return", "boss", "funding", "1");
        let gateway = std::ptr::eq(role, &books.gateway);
        let (state, constraint) = if gateway {
            (CHECK_VIOLATION, Some(ROUTE))
        } else {
            (PERMISSION_DENIED, None)
        };
        refused(role, back, state, constraint).await;
    }
    for role in [&books.gateway, &books.steward] {
        for sql in [
            "update geekofio.agent_allowance set monthly_micros = 1000",
            "delete from geekofio.agent_allowance",
            "insert into geekofio.agent_allowance (agent_id, monthly_micros, set_at)
             values (1, 1, now())",
            "update geekofio.spending_total set rolled = '-infinity'",
            "select geekofio.allowance_apply(now())",
        ] {
            denied(role, sql).await;
        }
    }
    for sql in [
        "update geekofio.agent_allowance set monthly_micros = 1000",
        "delete from geekofio.agent_allowance",
        "truncate geekofio.agent_allowance",
    ] {
        let sql = format!("set session_replication_role = replica; {sql}");
        refused(&books.owner, sql, "23001", None).await;
    }
    for (sql, state, constraint) in [
        (
            allowance_of("zed", -1),
            CHECK_VIOLATION,
            "agent_allowance_not_negative",
        ),
        (
            "insert into geekofio.agent_allowance (agent_id, monthly_micros) values (99, 1)"
                .to_owned(),
            FOREIGN_KEY_VIOLATION,
            "agent_allowance_of_an_agent",
        ),
    ] {
        refused(&books.gateway, sql, state, Some(constraint)).await;
    }
}

#[sqlx::test(migrations = false)]
async fn the_log_holds_one_entry_for_each_of_the_stewards_allowances(pool: PgPool) {
    let books = company(pool, 1000, &TEAM).await;
    top(&books, "boss", 100).await;
    under(&books, "zed", 40).await;
    top(&books, "boss", 0).await;

    append(&books.gateway).await;
    append(&books.gateway).await;

    let entries: Vec<(String, String)> = sqlx::query_as(
        "select resource, context::text from geekofio.audit_entry
          where action = 'Geekofio::Action::\"setAllowance\"' order by sequence",
    )
    .fetch_all(&books.owner)
    .await
    .unwrap();
    let resources: Vec<&str> = entries.iter().map(|entry| entry.0.as_str()).collect();
    assert_eq!(
        resources,
        [r#"Geekofio::Allowance::"1""#, r#"Geekofio::Allowance::"3""#]
    );
    assert!(entries[0].1.contains("100"), "{entries:?}");
    assert!(entries[0].1.contains("boss"), "{entries:?}");
}
