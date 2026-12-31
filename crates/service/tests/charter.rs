//! Plain Cedar allows or holds every call here. Each is refused only because the charter
//! recorded as in force does not have the gateway's policy files.

mod common;

use std::time::{Duration, SystemTime};

use common::act::*;
use common::held::*;
use common::recorded::Sources;
use common::*;
use geekofio_audit::ReasonCode;
use geekofio_gateway::{DenyReason, PolicyFiles};
use geekofio_service::{Call, ConstructionError, Gateway, Outcome, ServiceError};
use geekofio_store::approval::RequestId;
use geekofio_store::{StoreError, lease};
use sqlx::PgPool;

const BIG: i64 = THRESHOLD + 1;
const NONE: &str = "none is recorded";
const UNTRUSTED: &str = "the record could not be read: \
                         the record of the charter in force cannot be trusted";

fn hex(bytes: [u8; 32]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn own() -> [u8; 32] {
    PolicyFiles::CARRIED.sha256()
}

fn one_byte_off() -> [u8; 32] {
    let mut other = own();
    other[31] ^= 1;
    other
}

fn differs(recorded: [u8; 32], gateway: [u8; 32]) -> String {
    format!(
        "the record names policy files {}, this gateway has {}",
        hex(recorded),
        hex(gateway)
    )
}

fn no_charter(case: &str) -> DenyReason {
    DenyReason::NoCharterInForce {
        message: case.to_owned(),
    }
}

fn overtaken_by(case: &str) -> DenyReason {
    overtaken(&format!("no matching charter is in force: {case}"))
}

/// What only the tables' owner can do, and no release has ever been recorded after it.
const FORGET: &str = "
    alter table geekofio.charter_in_force disable trigger charter_in_force_is_final;
    delete from geekofio.charter_in_force;
    alter table geekofio.charter_in_force enable always trigger charter_in_force_is_final";

/// What was asked and approved while the record matched, and is still to be used.
struct Waiting {
    claim: RequestId,
    action: RequestId,
}

async fn waiting_on_the_steward(world: &World) -> Waiting {
    let claim = held(world.call("lead", publish()).await);
    world.answer(claim, true).await;
    let action = waiting(act(world, "lead", "held", create("big", BIG)).await);
    world.tally(1).await;
    world.answer(action, true).await;
    Waiting { claim, action }
}

async fn untouched(world: &World) -> [i64; 4] {
    [
        world.count("geekofio.agent").await,
        world.count("geekofio.ledger_transaction").await,
        world.count("geekofio.approval_request").await,
        world.count("geekofio.approval_use").await,
    ]
}

/// Every way in, through `gateway`: nothing is permitted, held, claimed or carried out, and each
/// try is logged with `case`.
async fn refuses_every_path(world: &World, gateway: &Gateway, waits: &Waiting, case: &str) {
    let before = untouched(world).await;
    let lead = uid("lead");
    for call in [read_task(), publish(), create("new", 1)] {
        let outcome = gateway.call(&lead, call.clone()).await.unwrap();
        assert_eq!(denied(outcome), no_charter(case), "call {call:?}");
    }
    let outcome = gateway.claim(&lead, publish(), waits.claim).await.unwrap();
    assert_eq!(denied(outcome), no_charter(case), "claim");
    for (name, call) in [("new", create("new", 1)), ("bigger", create("bigger", BIG))] {
        let acted = act_on(gateway, "lead", name, call).await;
        assert_eq!(refusal(acted), ReasonCode::NoCharterInForce, "act {name}");
    }
    let acted = act_on(gateway, "lead", "held", create("big", BIG)).await;
    assert_eq!(
        waiting(acted),
        waits.action,
        "an approved action stays held"
    );
    world.tally(7).await;

    assert_eq!(untouched(world).await, before);
    let log = world.log().await;
    for row in &log[log.len() - 7..] {
        assert_eq!(
            row.reason.as_deref(),
            Some("no_charter_in_force"),
            "{row:?}"
        );
        assert_eq!(row.detail(), case);
    }
}

/// The same calls, which the matching record lets through.
async fn permits_every_path(world: &World, gateway: &Gateway, waits: &Waiting) {
    let lead = uid("lead");
    allowed(gateway.call(&lead, read_task()).await.unwrap());
    held(gateway.call(&lead, publish()).await.unwrap());
    allowed(gateway.call(&lead, create("free", 1)).await.unwrap());
    allowed(gateway.claim(&lead, publish(), waits.claim).await.unwrap());
    done(act_on(gateway, "lead", "carried", create("new", 1)).await);
    waiting(act_on(gateway, "lead", "asked", create("bigger", BIG)).await);
    done(act_on(gateway, "lead", "held", create("big", BIG)).await);
    // The claim logs two, and each of the two actions carried out logs two.
    world.tally(10).await;
}

#[sqlx::test(migrations = false)]
async fn with_no_record_every_call_path_refuses_what_cedar_would_allow(pool: PgPool) {
    let world = World::new(pool).await;
    let waits = waiting_on_the_steward(&world).await;
    world.sql(FORGET).await;

    refuses_every_path(&world, &world.gateway, &waits, NONE).await;

    world.record(PolicyFiles::CARRIED).await;
    permits_every_path(&world, &world.gateway, &waits).await;
    world.finish().await;
}

#[sqlx::test(migrations = false)]
async fn a_recorded_hash_one_byte_off_refuses_every_call_path(pool: PgPool) {
    let world = World::new(pool).await;
    let waits = waiting_on_the_steward(&world).await;
    world.record_hash(one_byte_off()).await;

    let case = differs(one_byte_off(), own());
    refuses_every_path(&world, &world.gateway, &waits, &case).await;

    world.record(PolicyFiles::CARRIED).await;
    permits_every_path(&world, &world.gateway, &waits).await;
    world.finish().await;
}

#[sqlx::test(migrations = false)]
async fn a_gateway_with_other_policy_files_than_recorded_refuses_every_call_path(pool: PgPool) {
    let world = World::new(pool).await;
    let waits = waiting_on_the_steward(&world).await;
    // The same policies to Cedar, in one byte more.
    let mut sources = Sources::charter();
    sources.permitted.push('\n');
    let other = Gateway::new(sources.files(), world.books.clone(), config()).unwrap();

    let case = differs(own(), sources.files().sha256());
    refuses_every_path(&world, &other, &waits, &case).await;

    permits_every_path(&world, &world.gateway, &waits).await;
    world.finish().await;
}

#[sqlx::test(migrations = false)]
async fn a_gateway_before_any_record_exists_refuses_and_spends_no_name(pool: PgPool) {
    let world = World::unrecorded(pool).await;
    lease::check_in(&world.steward, DAY).await.unwrap();
    let agents = world.count("geekofio.agent").await;

    let reason = denied(world.call("lead", create("new", 1)).await);
    assert_eq!(reason, no_charter(NONE), "nothing is recorded");
    assert_eq!(world.count("geekofio.agent").await, agents);
    let rules = forbidden().remove(0);
    let reason = denied(world.call("lead", rules).await);
    assert_eq!(reason, forbidden_for("lead", no_charter(NONE)));

    world.record(PolicyFiles::CARRIED).await;
    allowed(world.call("lead", create("new", 1)).await);
    world.finish().await;
}

/// The record stops matching between the decision and the last look before the permit.
#[sqlx::test(migrations = false)]
async fn a_record_changed_after_the_decision_cancels_the_allow(pool: PgPool) {
    let world = World::new(pool).await;
    let case = differs(one_byte_off(), own());
    for call in [read_task(), create("new", 1)] {
        world.record(PolicyFiles::CARRIED).await;
        let change = world.record_hash(one_byte_off());
        let outcome = call_around(&world, "lead", call, change).await;
        assert_eq!(denied(outcome.unwrap()), overtaken_by(&case), "no permit");
        world.tally(2).await;
        let log = world.log().await;
        let [.., allow, last] = log.as_slice() else {
            panic!("{log:?}");
        };
        assert_eq!([&*allow.outcome, &*last.outcome], ["allow", "deny"]);
        assert!(cancels(last, allow), "{last:?}");
        assert_eq!(
            last.detail(),
            format!("no matching charter is in force: {case}")
        );
    }
    assert_never_starts(&world, "new").await;

    world.record(PolicyFiles::CARRIED).await;
    let outcome = call_around(&world, "lead", read_task(), async {}).await;
    allowed(outcome.unwrap());
    world.tally(1).await;
    world.finish().await;
}

#[sqlx::test(migrations = false)]
async fn a_record_changed_after_the_decision_files_nothing_for_the_steward(pool: PgPool) {
    let world = World::new(pool).await;
    let change = world.record_hash(one_byte_off());
    let outcome = call_around(&world, "lead", publish(), change).await;
    let case = differs(one_byte_off(), own());
    assert_eq!(denied(outcome.unwrap()), overtaken_by(&case), "not held");
    world.tally(2).await;
    assert_eq!(world.count("geekofio.approval_request").await, 0);

    world.record(PolicyFiles::CARRIED).await;
    held(world.call("lead", publish()).await);
    world.finish().await;
}

#[sqlx::test(migrations = false)]
async fn a_record_changed_while_a_claim_waits_permits_nothing(pool: PgPool) {
    let world = World::new(pool).await;
    let id = approved(&world, "worker", publish()).await;
    let change = world.record_hash(one_byte_off());
    let outcome = claim_around(&world, "worker", publish(), id, change).await;
    let case = differs(one_byte_off(), own());
    assert_eq!(denied(outcome), overtaken_by(&case), "no permit");
    world.tally(2).await;
    assert_eq!(
        last_outcomes(&world, 2).await,
        ["needs_approval", "overtaken"]
    );

    world.record(PolicyFiles::CARRIED).await;
    let id = approved(&world, "worker", publish()).await;
    let outcome = claim_around(&world, "worker", publish(), id, async {}).await;
    allowed(outcome);
    world.tally(2).await;
    world.finish().await;
}

#[sqlx::test(migrations = false)]
async fn a_record_changed_while_the_claim_is_logged_cancels_the_allow(pool: PgPool) {
    let world = World::new(pool).await;
    let id = approved(&world, "worker", publish()).await;
    let row = world.hold(row_of(id)).await;
    let agent = uid("worker");
    let (outcome, ()) = tokio::join!(world.gateway.claim(&agent, publish(), id), async {
        world.until_waiting(1, "approval_use").await;
        // Recorded between the claim's two entries.
        let log = world.hold_log().await;
        row.commit().await.unwrap();
        world.until_waiting(1, LOG).await;
        world.record_hash(one_byte_off()).await;
        log.commit().await.unwrap();
    });
    let case = differs(one_byte_off(), own());
    assert_eq!(denied(outcome.unwrap()), overtaken_by(&case), "no permit");
    world.tally(3).await;
    let log = world.log().await;
    let [.., claimed, last] = log.as_slice() else {
        panic!("{log:?}");
    };
    assert_eq!(claimed.outcome, "allow");
    assert!(cancels(last, claimed), "{last:?}");
    world.finish().await;
}

/// Holds the log while an action is decided or carried out, so that another release is recorded
/// before its last look.
async fn act_around(world: &World, name: &str, budget: i64) -> geekofio_service::Acted {
    let log = world.hold_log().await;
    let (acted, ()) = tokio::join!(act(world, "lead", name, create(name, budget)), async {
        world.until_waiting(1, LOG).await;
        world.record_hash(one_byte_off()).await;
        log.commit().await.unwrap();
    });
    acted
}

#[sqlx::test(migrations = false)]
async fn a_record_changed_before_an_effect_commits_leaves_it_unmade(pool: PgPool) {
    let world = World::new(pool).await;
    let case = differs(one_byte_off(), own());

    let acted = act_around(&world, "new", 1).await;
    assert_eq!(refusal(acted), ReasonCode::Overtaken, "not carried out");
    assert_eq!(
        world.last().await.detail(),
        format!("no matching charter is in force: {case}")
    );
    assert!(!active(&world, "new").await);
    assert_eq!(movements(&world).await, 0);

    world.record(PolicyFiles::CARRIED).await;
    done(act(&world, "lead", "other", create("other", 1)).await);
}

#[sqlx::test(migrations = false)]
async fn a_record_changed_before_an_action_is_filed_files_nothing(pool: PgPool) {
    let world = World::new(pool).await;

    let acted = act_around(&world, "big", BIG).await;
    assert_eq!(refusal(acted), ReasonCode::Overtaken, "not held");
    assert_eq!(world.count("geekofio.approval_request").await, 0);

    world.record(PolicyFiles::CARRIED).await;
    waiting(act(&world, "lead", "other", create("other", BIG)).await);
}

#[sqlx::test(migrations = false)]
async fn a_record_changed_before_an_approved_effect_keeps_the_approval(pool: PgPool) {
    let world = World::new(pool).await;
    let request = waiting(act(&world, "lead", "k", create("new", BIG)).await);
    world.answer(request, true).await;
    let log = world.hold_log().await;
    let (acted, ()) = tokio::join!(act(&world, "lead", "k", create("new", BIG)), async {
        world.until_waiting(1, LOG).await;
        world.record_hash(one_byte_off()).await;
        log.commit().await.unwrap();
    });
    assert_eq!(waiting(acted), request, "not carried out");
    assert_eq!(world.count("geekofio.approval_use").await, 0);
    assert!(!active(&world, "new").await);

    world.record(PolicyFiles::CARRIED).await;
    done(act(&world, "lead", "k", create("new", BIG)).await);
}

const TAMPER: &str = "
    alter table geekofio.charter_in_force disable trigger charter_in_force_is_final;
    alter table geekofio.charter_in_force drop constraint charter_in_force_version;
    update geekofio.charter_in_force set charter_version = 'latest'";

const MEND: &str = "update geekofio.charter_in_force set charter_version = 'v1.0.0'";

#[sqlx::test(migrations = false)]
async fn a_tampered_row_that_still_names_the_right_files_refuses(pool: PgPool) {
    let world = World::new(pool).await;
    // The adoption is in the log before the row is touched.
    allowed(world.call("lead", read_task()).await);
    world.sql(TAMPER).await;

    let reason = denied(world.call("lead", read_task()).await);
    assert_eq!(
        reason,
        no_charter(UNTRUSTED),
        "an untrusted row is not a record"
    );

    world.sql(MEND).await;
    allowed(world.call("lead", read_task()).await);
    world.finish().await;
}

/// The log writer reads each record it has not logged, so here the refusal cannot be written.
#[sqlx::test(migrations = false)]
async fn an_untrusted_row_not_yet_logged_blocks_the_log_and_so_the_call(pool: PgPool) {
    let world = World::new(pool).await;
    world.sql(TAMPER).await;

    let outcome = world.gateway.call(&uid("lead"), read_task()).await;
    assert!(
        matches!(outcome, Err(ServiceError::Log(StoreError::CharterRecord))),
        "an untrusted row is not a record: {outcome:?}"
    );
    assert_eq!(world.entries().await, 0);

    world.sql(MEND).await;
    allowed(world.call("lead", read_task()).await);
    world.finish().await;
}

/// The log writer needs the same columns, so here the refusal cannot be written either.
#[sqlx::test(migrations = false)]
async fn a_record_the_gateway_may_not_select_blocks_the_log_and_so_the_call(pool: PgPool) {
    let world = World::new(pool).await;
    let column = "(policies_sha256) on geekofio.charter_in_force";
    world
        .sql(format!("revoke select {column} from geekofio_gateway"))
        .await;

    let outcome = world.gateway.call(&uid("lead"), read_task()).await;
    assert!(
        matches!(outcome, Err(ServiceError::Log(StoreError::Database(_)))),
        "an unreadable record is not a match: {outcome:?}"
    );
    assert_eq!(world.entries().await, 0);

    world
        .sql(format!("grant select {column} to geekofio_gateway"))
        .await;
    allowed(world.call("lead", read_task()).await);
    world.finish().await;
}

#[sqlx::test(migrations = false)]
async fn a_log_the_gateway_may_not_write_permits_nothing(pool: PgPool) {
    let world = World::new(pool).await;
    world.sql(FORGET).await;
    world
        .sql("revoke insert on geekofio.audit_entry from geekofio_gateway")
        .await;
    let error = world.gateway.call(&uid("lead"), read_task()).await;
    assert!(matches!(error, Err(ServiceError::Log(_))), "{error:?}");

    world
        .sql("grant insert on geekofio.audit_entry to geekofio_gateway")
        .await;
    world.record(PolicyFiles::CARRIED).await;
    let outcome = world.gateway.call(&uid("lead"), read_task()).await;
    assert!(matches!(outcome, Ok(Outcome::Permitted(_))), "{outcome:?}");
}

/// The record is matching and logged at the decision, and `change` lands before the last look.
async fn spoiled_before_the_last_look(world: &World, call: Call, change: &str, case: &str) {
    allowed(world.call("lead", read_task()).await);
    let outcome = call_around(world, "lead", call, world.sql(change)).await;
    assert_eq!(denied(outcome.unwrap()), overtaken_by(case), "no permit");
    world.tally(2).await;
    let log = world.log().await;
    let [.., allow, last] = log.as_slice() else {
        panic!("{log:?}");
    };
    assert_eq!(allow.outcome, "allow");
    assert!(cancels(last, allow), "{last:?}");
}

#[sqlx::test(migrations = false)]
async fn a_row_tampered_after_the_decision_cancels_the_allow(pool: PgPool) {
    let world = World::new(pool).await;
    spoiled_before_the_last_look(&world, read_task(), TAMPER, UNTRUSTED).await;

    world.sql(MEND).await;
    allowed(world.call("lead", read_task()).await);
    world.finish().await;
}

#[sqlx::test(migrations = false)]
async fn a_record_removed_after_the_decision_cancels_the_allow(pool: PgPool) {
    let world = World::new(pool).await;
    spoiled_before_the_last_look(&world, create("new", 1), FORGET, NONE).await;
    assert!(common::act::retired(&world, "new").await);

    world.record(PolicyFiles::CARRIED).await;
    allowed(world.call("lead", read_task()).await);
    world.finish().await;
}

#[sqlx::test(migrations = false)]
async fn a_record_changed_before_a_held_call_is_filed_files_nothing(pool: PgPool) {
    let world = World::new(pool).await;
    // Holds the filing back, after the look that comes ahead of it.
    let table = world.hold_table("approval_request", "exclusive").await;
    let lead = uid("lead");
    let (outcome, ()) = tokio::join!(world.gateway.call(&lead, create("new", BIG)), async {
        world.until_waiting(1, "geekofio.approval_request").await;
        world.record_hash(one_byte_off()).await;
        table.commit().await.unwrap();
    });

    let case = differs(one_byte_off(), own());
    assert_eq!(denied(outcome.unwrap()), overtaken_by(&case), "not held");
    world.tally(2).await;
    let log = world.log().await;
    let [.., filed, last] = log.as_slice() else {
        panic!("{log:?}");
    };
    assert_eq!(filed.outcome, "needs_approval");
    assert!(cancels(last, filed), "{last:?}");
    assert_eq!(world.count("geekofio.approval_request").await, 0);
    assert_never_starts(&world, "new").await;

    world.record(PolicyFiles::CARRIED).await;
    held(world.call("lead", create("other", BIG)).await);
    world.finish().await;
}

/// Holds `act` at its write to `table`, past its first entry in the log, and records another
/// release there.
async fn act_held_at(world: &World, table: &str, budget: i64) -> geekofio_service::Acted {
    world
        .sql(format!(
            "create function public.pause() returns trigger language plpgsql
                 security definer as $$
                 begin perform pg_advisory_xact_lock(42); return new; end $$;
             create trigger pause before insert on geekofio.{table}
                 for each row execute function public.pause()"
        ))
        .await;
    let pause = world
        .hold("select pg_advisory_xact_lock(42)".to_owned())
        .await;
    let (acted, ()) = tokio::join!(act(world, "lead", "new", create("new", budget)), async {
        world.until_waiting(1, &format!("geekofio.{table}")).await;
        world.record_hash(one_byte_off()).await;
        pause.commit().await.unwrap();
    });
    world.sql("drop function public.pause() cascade").await;
    acted
}

#[sqlx::test(migrations = false)]
async fn the_record_is_read_after_the_last_write_of_an_effect(pool: PgPool) {
    let world = World::new(pool).await;

    let acted = act_held_at(&world, "action_end", 1).await;
    assert_eq!(refusal(acted), ReasonCode::Overtaken, "not carried out");
    assert!(!active(&world, "new").await);
    assert_eq!(movements(&world).await, 0);
}

/// The new subordinate is one of the agents the last look reads.
#[sqlx::test(migrations = false)]
async fn a_subordinate_that_expires_before_its_create_commits_is_not_made(pool: PgPool) {
    let world = World::new(pool).await;
    world
        .sql(
            "create function public.pause() returns trigger language plpgsql
                 security definer as $$
                 begin perform pg_advisory_xact_lock(42); return new; end $$;
             create trigger pause before insert on geekofio.action_end
                 for each row execute function public.pause()",
        )
        .await;
    let pause = world
        .hold("select pg_advisory_xact_lock(42)".to_owned())
        .await;
    let brief = Call::CreateSubordinate {
        agent: "new".to_owned(),
        expires_at: SystemTime::now() + Duration::from_secs(3),
        budget_micros: 1,
        kind: common::any::kind(),
    };
    let (acted, ()) = tokio::join!(act(&world, "lead", "new", brief), async {
        world.until_waiting(1, "geekofio.action_end").await;
        until_expired(&world, "new").await;
        pause.commit().await.unwrap();
    });

    assert_eq!(refusal(acted), ReasonCode::Overtaken, "not carried out");
    assert!(!active(&world, "new").await);
    assert_eq!(movements(&world).await, 0);
}

#[sqlx::test(migrations = false)]
async fn the_record_is_read_after_the_last_write_of_a_filing(pool: PgPool) {
    let world = World::new(pool).await;

    let acted = act_held_at(&world, "action_held", BIG).await;
    assert_eq!(refusal(acted), ReasonCode::Overtaken, "not held");
    assert_eq!(world.count("geekofio.approval_request").await, 0);
    assert!(common::act::retired(&world, "new").await);
}

/// As after a stop and its resume, a permit from before stays dead.
#[sqlx::test(migrations = false)]
async fn a_permit_dies_when_another_record_is_made_and_stays_dead(pool: PgPool) {
    let world = World::new(pool).await;
    for recorded in [one_byte_off(), own()] {
        world.record(PolicyFiles::CARRIED).await;
        let permit = permitted(world.call("lead", read_task()).await);
        assert!(permit.good_at(&world.gateway).await, "still matching");

        world.record_hash(recorded).await;
        assert!(!permit.good_at(&world.gateway).await, "replaced");

        world.record(PolicyFiles::CARRIED).await;
        assert!(!permit.good_at(&world.gateway).await, "not revived");
        let fresh = permitted(world.call("lead", read_task()).await);
        assert!(fresh.good_at(&world.gateway).await);
    }
    world.finish().await;
}

#[sqlx::test(migrations = false)]
async fn a_permit_is_not_good_while_the_record_cannot_be_trusted(pool: PgPool) {
    let world = World::new(pool).await;
    let permit = permitted(world.call("lead", read_task()).await);
    assert!(permit.good_at(&world.gateway).await);

    world.sql(TAMPER).await;
    assert!(!permit.good_at(&world.gateway).await, "an error");
    // The record itself was never replaced.
    world.sql(MEND).await;
    assert!(permit.good_at(&world.gateway).await);

    world.sql(FORGET).await;
    assert!(!permit.good_at(&world.gateway).await, "no record");
    world.finish().await;
}

#[sqlx::test(migrations = false)]
async fn a_permit_is_not_good_to_a_gateway_with_other_policy_files(pool: PgPool) {
    let world = World::new(pool).await;
    let mut sources = Sources::charter();
    sources.permitted.push('\n');
    let other = Gateway::new(sources.files(), world.books.clone(), config()).unwrap();
    let permit = permitted(world.call("lead", read_task()).await);

    assert!(!permit.good_at(&other).await, "not the recorded files");
    assert!(permit.good_at(&world.gateway).await);
    world.finish().await;
}

/// The new subordinate is one of the agents the look before a filing reads.
#[sqlx::test(migrations = false)]
async fn a_subordinate_retired_before_its_create_is_filed_files_nothing(pool: PgPool) {
    let world = World::new(pool).await;
    world
        .sql(
            "create function public.pause() returns trigger language plpgsql
                 security definer as $$
                 begin perform pg_advisory_xact_lock(42); return new; end $$;
             create trigger pause before insert on geekofio.action_held
                 for each row execute function public.pause()",
        )
        .await;
    let pause = world
        .hold("select pg_advisory_xact_lock(42)".to_owned())
        .await;
    let (acted, ()) = tokio::join!(act(&world, "lead", "new", create("new", BIG)), async {
        world.until_waiting(1, "geekofio.action_held").await;
        retire_now(&world, "new").await;
        pause.commit().await.unwrap();
    });

    assert_eq!(refusal(acted), ReasonCode::Overtaken, "not held");
    assert_eq!(world.count("geekofio.approval_request").await, 0);
}

/// The registry's rows that a create could add to.
async fn registered(world: &World) -> [i64; 4] {
    [
        world.count("geekofio.agent").await,
        world.count("geekofio.agent_kind").await,
        world.count("geekofio.agent_kind_action").await,
        world.count("geekofio.agent_kind_approval").await,
    ]
}

/// The kind is approved, so only the charter stands between the call and the subordinate.
#[sqlx::test(migrations = false)]
async fn with_no_record_a_create_under_an_approved_kind_registers_nothing(pool: PgPool) {
    let world = World::new(pool).await;
    world.sql(FORGET).await;
    let before = registered(&world).await;

    let reason = denied(world.call("lead", create("new", 1)).await);
    assert_eq!(reason, no_charter(NONE), "nothing is recorded");
    let acted = act(&world, "lead", "a", create("other", 1)).await;
    assert_eq!(refusal(acted), ReasonCode::NoCharterInForce);
    assert_eq!(registered(&world).await, before);

    world.record(PolicyFiles::CARRIED).await;
    allowed(
        world
            .gateway
            .call(&uid("lead"), create("new", 1))
            .await
            .unwrap(),
    );
    done(act(&world, "lead", "b", create("other", 1)).await);
    let [agents, ..] = registered(&world).await;
    assert_eq!(agents, before[0] + 2);
}

#[sqlx::test(migrations = false)]
async fn policy_files_that_do_not_load_make_no_gateway(pool: PgPool) {
    let not_text = PolicyFiles {
        permitted: b"\xff",
        ..PolicyFiles::CARRIED
    };
    let refused = Gateway::new(not_text, pool.clone(), config()).err();
    assert!(
        matches!(refused, Some(ConstructionError::NotText("permitted.cedar"))),
        "{refused:?}"
    );
    let not_policies = PolicyFiles {
        autonomous: b"permit (",
        ..PolicyFiles::CARRIED
    };
    let refused = Gateway::new(not_policies, pool, config()).err();
    assert!(
        matches!(refused, Some(ConstructionError::Policies(_))),
        "{refused:?}"
    );
}
