//! Every migration, and then each module's writes and reads, run with look-alikes first on the
//! search path and reach none of them.

#[path = "common/agents.rs"]
mod agent;
#[path = "common/ledger.rs"]
mod books;
mod common;

use std::fs;
use std::time::Duration;

use agent::{tomorrow, uid};
use books::{assert_overdraws, micros};
use common::any::agents;
use common::approval::{claim, file, intact, publish};
use common::audit::{append, assert_sound, raw_insert, try_append};
use common::planted::{CALLED, OPEN_DEFAULTS, PLANTED};
use common::{DAY, backdate, check_in, code, decide, migrate, run, session};
use geekofio_audit::{Anchor, Outcome};
use geekofio_gateway::Decision;
use geekofio_store::action::{self, ActionError, Begun, Caller, Ending, Key, State};
use geekofio_store::approval::{self, Claim, Standing};
use geekofio_store::audit;
use geekofio_store::charter::{self, InForce, Release};
use geekofio_store::instance;
use geekofio_store::lease;
use geekofio_store::ledger::{self, Account, Written};
use geekofio_store::pilot::{self, Confirmations, Pilot};
use geekofio_store::reservation::{self, Charge, Token};
use geekofio_store::stop;
use geekofio_store::text;
use geekofio_store::transaction;
use sqlx::{AssertSqlSafe, PgPool};

const SHADOWED: &str = "set search_path = public, pg_catalog";

/// Anything of the store's that was bound to a planted object when it was made.
const BOUND: &str = "
    select held.name from (
        select (pg_catalog.pg_identify_object(d.classid, d.objid, d.objsubid)).identity
                   as name,
               d.refclassid, d.refobjid
          from pg_catalog.pg_depend d
    ) held
     where held.name operator(pg_catalog.~~) '%geekofio.%'
       and (pg_catalog.pg_identify_object(held.refclassid, held.refobjid, 0)).schema
           operator(pg_catalog.=) 'public'
";

/// What `public` holds, by catalog. A row's `xmin` changes when the object is replaced, and its
/// access list when it is granted or revoked.
const IN_PUBLIC: &str = "
    select (pg_catalog.pg_identify_object(held.catalog, held.id, 0)).type
               operator(pg_catalog.||) ' '
               operator(pg_catalog.||)
               (pg_catalog.pg_identify_object(held.catalog, held.id, 0)).identity
               operator(pg_catalog.||) ' @ '
               operator(pg_catalog.||) held.version
               operator(pg_catalog.||) ' '
               operator(pg_catalog.||) coalesce(held.acl, '')
      from (
          select 'pg_catalog.pg_class'::pg_catalog.regclass::pg_catalog.oid as catalog,
                 oid as id, relnamespace as space, xmin::pg_catalog.text as version,
                 relacl::pg_catalog.text as acl
            from pg_catalog.pg_class
           union all
          select 'pg_catalog.pg_proc'::pg_catalog.regclass::pg_catalog.oid, oid, pronamespace, xmin::pg_catalog.text,
                 proacl::pg_catalog.text
            from pg_catalog.pg_proc
           union all
          select 'pg_catalog.pg_type'::pg_catalog.regclass::pg_catalog.oid, oid, typnamespace, xmin::pg_catalog.text,
                 typacl::pg_catalog.text
            from pg_catalog.pg_type
           union all
          select 'pg_catalog.pg_operator'::pg_catalog.regclass::pg_catalog.oid, oid, oprnamespace, xmin::pg_catalog.text,
                 null::pg_catalog.text
            from pg_catalog.pg_operator
      ) held
     where held.space operator(pg_catalog.=)
               'public'::pg_catalog.regnamespace::pg_catalog.oid
     order by 1
";

async fn in_public(pool: &PgPool) -> Vec<String> {
    sqlx::query_scalar(IN_PUBLIC).fetch_all(pool).await.unwrap()
}

/// The names of the objects that `change` makes, replaces or grants on.
async fn changed_in_public(owner: &PgPool, pool: &PgPool, change: &'static str) -> Vec<String> {
    let before = in_public(pool).await;
    run(owner, change).await;
    let after = in_public(pool).await;
    let new = after.iter().filter(|object| !before.contains(object));
    new.filter_map(|object| object.split(" @ ").next())
        .map(str::to_owned)
        .collect()
}

/// Whether a migration names the trigger type without its schema.
fn returns_bare_trigger(sql: &str) -> bool {
    let code: String = sql
        .lines()
        .map(|line| line.split("--").next().unwrap_or_default())
        .collect::<Vec<_>>()
        .join(" ")
        .to_ascii_lowercase();
    let words: Vec<&str> = code
        .split(|c: char| !(c.is_alphanumeric() || c == '_' || c == '.' || c == '"'))
        .filter(|word| !word.is_empty())
        .collect();
    words
        .windows(2)
        .any(|pair| pair[0] == "returns" && pair[1].trim_matches('"') == "trigger")
}

/// Runs every file in the migrations directory as it is written, in order. `migrate` pins the
/// search path, which would hide an unqualified name.
fn migration_files() -> Vec<(i64, std::path::PathBuf)> {
    let directory = concat!(env!("CARGO_MANIFEST_DIR"), "/migrations");
    let mut files: Vec<(i64, std::path::PathBuf)> = fs::read_dir(directory)
        .unwrap()
        .map(|entry| {
            let path = entry.unwrap().path();
            let name = path.file_name().unwrap().to_str().unwrap();
            assert!(name.ends_with(".sql"), "{name}");
            let version = name.split('_').next().unwrap().parse().unwrap();
            (version, path)
        })
        .collect();
    files.sort();
    let shipped: Vec<i64> = sqlx::migrate!().iter().map(|one| one.version).collect();
    assert_eq!(files.iter().map(|file| file.0).collect::<Vec<_>>(), shipped);
    files
}

async fn run_every_migration(pool: &PgPool) {
    for (_, path) in migration_files() {
        let sql = fs::read_to_string(&path).unwrap();
        sqlx::raw_sql(AssertSqlSafe(sql))
            .execute(pool)
            .await
            .unwrap_or_else(|error| panic!("{}: {error}", path.display()));
    }
}

async fn called(pool: &PgPool) -> bool {
    sqlx::query_scalar(CALLED).fetch_one(pool).await.unwrap()
}

async fn shadowed(pool: &PgPool, role: &'static str) -> PgPool {
    let session = session(pool, SHADOWED).await;
    run(&session, role).await;
    session
}

#[sqlx::test(migrations = false)]
async fn planted_names_reach_no_migration_and_no_module(pool: PgPool) {
    run(&pool, OPEN_DEFAULTS).await;
    run(&pool, PLANTED).await;
    let owner = session(&pool, SHADOWED).await;
    let planted = in_public(&pool).await;

    run_every_migration(&owner).await;
    assert!(!called(&pool).await, "a migration called a planted name");
    assert_eq!(in_public(&pool).await, planted);

    let gateway = shadowed(&pool, "set role geekofio_gateway").await;
    let steward = shadowed(&pool, "set role geekofio_steward").await;
    let auditor = shadowed(&pool, "set role geekofio_auditor").await;
    use_lease(&gateway, &steward).await;
    use_approvals(&gateway, &steward).await;
    use_registry_and_ledger(&pool, &gateway, &steward).await;
    use_audit_log(&gateway, &auditor).await;
    use_stop(&gateway, &steward, &auditor).await;
    use_transaction(&owner, &gateway, &steward).await;
    use_actions(&owner, &gateway, &steward).await;
    use_text(&gateway, &steward).await;
    use_pilot(&gateway, &steward, &auditor).await;
    use_acting(&gateway).await;
    use_charter(&gateway, &steward, &auditor).await;
    use_allowances(&pool, &gateway, &steward, &auditor).await;

    assert!(!called(&pool).await, "a module called a planted name");
    let bound: Vec<String> = sqlx::query_scalar(BOUND).fetch_all(&pool).await.unwrap();
    assert_eq!(bound, [""; 0]);
    let open: Vec<(String, String)> = sqlx::query_as(
        "select p.proname::pg_catalog.text, pg_catalog.pg_get_userbyid(a.grantee)::pg_catalog.text
           from pg_catalog.pg_proc p
          cross join lateral pg_catalog.aclexplode(p.proacl) a
         where p.pronamespace operator(pg_catalog.=)
                   'geekofio'::pg_catalog.regnamespace::pg_catalog.oid
           and a.grantee operator(pg_catalog.<>) p.proowner
          order by 1, 2",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    let granted = [
        ("agent_allowance_top", "geekofio_gateway"),
        ("agent_allowance_top", "geekofio_steward"),
        ("agent_retire_expired", "geekofio_gateway"),
        ("kept_text_delete", "geekofio_steward"),
        ("ledger_hold_return", "geekofio_gateway"),
        ("month_roll", "geekofio_gateway"),
        ("month_roll", "geekofio_steward"),
        ("steward_stop_state", "geekofio_gateway"),
        ("steward_stop_state", "geekofio_steward"),
    ]
    .map(|(name, role)| (name.to_owned(), role.to_owned()));
    assert_eq!(open, granted);
    let stranger = session(&pool, "set role pg_monitor").await;
    assert_eq!(
        common::audit::database_code(&try_append(&stranger).await),
        "42501"
    );
}

/// `migrate` itself, over the whole set.
#[sqlx::test(migrations = false)]
async fn planted_names_do_not_reach_migrate(pool: PgPool) {
    run(&pool, OPEN_DEFAULTS).await;
    run(&pool, PLANTED).await;
    let caller = session(&pool, SHADOWED).await;
    let planted = in_public(&pool).await;

    migrate(&caller).await;

    assert!(!called(&pool).await, "`migrate` called a planted name");
    assert_eq!(in_public(&pool).await, planted);
    check_in(&pool, DAY).await;
    assert_eq!(decide(&lease::read(&pool).await), Decision::Allow);
}

#[sqlx::test(migrations = false)]
async fn a_migration_that_changes_public_is_seen(pool: PgPool) {
    run(&pool, PLANTED).await;
    let owner = session(&pool, SHADOWED).await;

    for (change, seen) in [
        (
            "create table widget (id pg_catalog.int4)",
            &[
                "table public.widget",
                "type public.widget",
                "type public.widget[]",
            ][..],
        ),
        (
            "create or replace function now() returns pg_catalog.timestamptz language sql as
               $$ select pg_catalog.now() $$",
            &["function public.now()"],
        ),
        (
            "grant select on public.pg_class to pg_monitor",
            &["table public.pg_class"],
        ),
    ] {
        assert_eq!(
            changed_in_public(&owner, &pool, change).await,
            seen,
            "{change}"
        );
    }
}

// 0003 and 0004 are applied, so their text is fixed.
#[test]
fn later_migrations_qualify_the_trigger_type() {
    for (version, path) in migration_files() {
        let sql = fs::read_to_string(&path).unwrap();
        let bare = returns_bare_trigger(&sql);
        assert_eq!(bare, [3, 4].contains(&version), "{}", path.display());
    }
    for sql in [
        "create function f() returns trigger language plpgsql",
        "RETURNS\n    Trigger",
        "returns \"trigger\" language sql",
    ] {
        assert!(returns_bare_trigger(sql), "{sql}");
    }
    for sql in [
        "create function f() returns pg_catalog.trigger language plpgsql",
        "-- returns trigger\n",
        "create trigger t before insert on u",
    ] {
        assert!(!returns_bare_trigger(sql), "{sql}");
    }
}

/// Shows that the checks above can fail.
#[sqlx::test(migrations = false)]
async fn a_planted_name_that_is_used_is_seen(pool: PgPool) {
    run(&pool, PLANTED).await;
    let owner = session(&pool, SHADOWED).await;
    assert!(!called(&pool).await);

    run(
        &owner,
        "create schema geekofio;
         create table geekofio.seen (name text)",
    )
    .await;
    let bound: Vec<String> = sqlx::query_scalar(BOUND).fetch_all(&pool).await.unwrap();
    assert_eq!(bound, ["geekofio.seen.name"]);

    sqlx::query("select now()")
        .execute(&owner)
        .await
        .expect_err("now() was not planted");
    assert!(called(&pool).await);
}

/// A key begun, seen and in conflict, and money moved under it once. It comes after
/// `use_registry_and_ledger`, whose second root `use_actions` funds.
async fn use_actions(owner: &PgPool, gateway: &PgPool, steward: &PgPool) {
    agents::create_root(steward, &uid("payee"), false, tomorrow())
        .await
        .unwrap();
    let key = Key::new("k").unwrap();
    let begun = action::begin(steward, Caller::Steward, &key, &[1; 32]).await;
    let Ok(Begun::New(id)) = begun else {
        panic!("{begun:?}");
    };
    let again = action::begin(steward, Caller::Steward, &key, &[1; 32]).await;
    assert_eq!(again.unwrap(), Begun::Seen(id, State::Begun));
    let other = action::begin(steward, Caller::Steward, &key, &[2; 32]).await;
    assert!(matches!(other, Err(ActionError::Conflict)), "{other:?}");
    assert_eq!(action::state(gateway, id).await.unwrap(), State::Begun);

    let payee = agent::text("payee");
    for expected in [Written::Now, Written::Before] {
        let funded = ledger::fund(owner, &payee, micros(1), "", Some(id)).await;
        assert_eq!(funded.unwrap(), expected);
    }
    // The same movement, looked up under the action's lock.
    let mut open = transaction(owner).await.unwrap();
    let funded = ledger::fund_in(&mut open, &payee, micros(1), "", Some(id)).await;
    assert_eq!(funded.unwrap(), Written::Before);
    open.commit().await.unwrap();
}

/// The right to a key, a held action and a free one each ended, and an account held for its
/// return. It comes after `use_actions`, which opens the account.
async fn use_acting(gateway: &PgPool) {
    let caller = Caller::Agent("a");
    let key = Key::new("acting").unwrap();
    let entered = action::enter(gateway, caller, &key).await.unwrap();
    entered.unwrap().release().await.unwrap();

    let mut ids = Vec::new();
    for name in ["held", "free"] {
        let key = Key::new(name).unwrap();
        let begun = action::begin(gateway, caller, &key, &[1; 32]).await;
        let Ok(Begun::New(id)) = begun else {
            panic!("{begun:?}");
        };
        ids.push(id);
    }
    let request = file(gateway, &publish()).await;
    let standing = approval::standing(gateway, request).await.unwrap();
    assert_eq!(standing, Standing::Pending);
    let first = append(gateway).await.sequence;
    let second = append(gateway).await.sequence;

    let mut open = transaction(gateway).await.unwrap();
    action::held_in(&mut open, ids[0], request).await.unwrap();
    action::end_held_in(&mut open, ids[0], Ending::Refused, first, None)
        .await
        .unwrap();
    open.commit().await.unwrap();
    let mut open = transaction(gateway).await.unwrap();
    action::end_in(&mut open, ids[1], Ending::Done, second, None)
        .await
        .unwrap();
    let free = ledger::hold_return_in(&mut open, &agent::text("payee")).await;
    assert_eq!(free.unwrap(), 1);
    open.commit().await.unwrap();
}

/// A text kept by each role, read, matched and deleted.
async fn use_text(gateway: &PgPool, steward: &PgPool) {
    let (id, _) = text::keep(gateway, "x").await.unwrap();
    let mut open = transaction(steward).await.unwrap();
    let (note, _) = text::keep_in(&mut open, "y").await.unwrap();
    open.commit().await.unwrap();
    assert_eq!(text::matches(gateway, id, "x").await.unwrap(), Some(true));
    assert_eq!(text::read(gateway, note).await.unwrap(), None);
    assert!(text::delete(steward, id).await.unwrap());
    assert!(text::delete(steward, note).await.unwrap());
}

/// Recorded, read every way, and logged by the gateway's next entry.
async fn use_pilot(gateway: &PgPool, steward: &PgPool, auditor: &PgPool) {
    assert_eq!(pilot::ended(gateway).await.unwrap(), Pilot::Running);
    let confirmed = Confirmations {
        legal_entity_exists: true,
        insured: true,
        may_lawfully_employ: true,
        results_published: true,
    };
    pilot::end(steward, confirmed).await.unwrap();
    let mut open = transaction(gateway).await.unwrap();
    let read = pilot::ended_in(&mut open).await.unwrap();
    open.commit().await.unwrap();
    assert!(matches!(read, Pilot::Ended(_)), "{read:?}");
    pilot::recorded_by(steward).await.unwrap();
    let before = assert_sound(auditor).await.count;
    append(gateway).await;
    assert_eq!(assert_sound(auditor).await.count, before + 2);
}

/// Recorded, read every way, and logged by the gateway's next entry.
async fn use_charter(gateway: &PgPool, steward: &PgPool, auditor: &PgPool) {
    assert_eq!(charter::in_force(gateway).await.unwrap(), InForce::None);
    let release = Release {
        version: "v1.2.3".to_owned(),
        commit: [1; 20],
        policies: [2; 32],
    };
    charter::adopt(steward, &release).await.unwrap();
    let read = charter::in_force(gateway).await.unwrap();
    assert!(matches!(read, InForce::Recorded { .. }), "{read:?}");
    assert!(charter::record(steward).await.unwrap().is_some());
    let before = assert_sound(auditor).await.count;
    append(gateway).await;
    append(gateway).await;
    assert_eq!(assert_sound(auditor).await.count, before + 3);
}

async fn use_lease(gateway: &PgPool, steward: &PgPool) {
    check_in(steward, DAY).await;
    assert_eq!(decide(&lease::read(gateway).await), Decision::Allow);
}

/// With the stop's and the resume's entries going into the log that `use_audit_log` began.
async fn use_stop(gateway: &PgPool, steward: &PgPool, auditor: &PgPool) {
    let action = publish();
    let held = file(gateway, &action).await;
    let made = stop::stop(steward, Some("drill")).await.unwrap();
    assert!(made.note_lost.is_none(), "{:?}", made.note_lost);
    let id = made.id;
    let ended = claim(gateway, held, &action).await;
    assert!(matches!(ended, Claim::Ended), "{ended:?}");
    let filed = approval::request(gateway, &action.proposal(), DAY).await;
    assert!(filed.is_err(), "{filed:?}");
    assert!(intact(steward).await.is_empty());
    let refused = lease::check_in(steward, DAY).await;
    assert!(refused.is_err(), "{refused:?}");
    assert_eq!(decide(&lease::read(gateway).await), common::LAPSED);
    common::resume(steward, id, "done").await.unwrap();
    check_in(steward, DAY).await;
    assert_eq!(decide(&lease::read(gateway).await), Decision::Allow);
    let read = stop::latest(auditor).await.unwrap().unwrap();
    let note = read.note.unwrap().text;
    let kept = text::read(steward, note).await.unwrap();
    assert_eq!(kept.as_deref(), Some("drill"));
    assert_eq!(text::read(gateway, note).await.unwrap(), None);
    append(gateway).await;
    assert_eq!(assert_sound(auditor).await.count, 8);
}

async fn use_approvals(gateway: &PgPool, steward: &PgPool) {
    let action = publish();
    let id = file(gateway, &action).await;
    let waiting = intact(steward).await;
    let outcome = claim(gateway, id, &action).await;
    assert!(matches!(outcome, Claim::Pending), "{outcome:?}");
    approval::decide(steward, id, true, &waiting[0].digest)
        .await
        .unwrap();
    let outcome = claim(gateway, id, &action).await;
    assert!(matches!(outcome, Claim::Approved), "{outcome:?}");
}

/// Every write a caller's transaction takes, after the others, whose counts these would move.
async fn use_transaction(owner: &PgPool, gateway: &PgPool, steward: &PgPool) {
    let (top, under) = (uid("top"), uid("under"));
    agents::create_root(steward, &top, false, tomorrow())
        .await
        .unwrap();
    let expires = tomorrow() - Duration::from_secs(60);
    agents::propose_subordinate(gateway, &top, &under, expires)
        .await
        .unwrap();
    let (top_text, under_text) = (agent::text("top"), agent::text("under"));
    let mut open = transaction(owner).await.unwrap();
    ledger::fund_in(&mut open, &top_text, micros(20), "", None)
        .await
        .unwrap();
    open.commit().await.unwrap();
    let action = publish();
    let id = file(gateway, &action).await;
    let filed = intact(steward).await;
    let digest = filed.iter().find(|one| one.id == id).unwrap().digest;
    approval::decide(steward, id, true, &digest).await.unwrap();

    let gone = uid("gone");
    agents::propose_subordinate(gateway, &top, &gone, expires)
        .await
        .unwrap();

    let mut open = transaction(gateway).await.unwrap();
    let outcome = approval::claim_in(&mut open, id, &action.proposal()).await;
    assert!(matches!(outcome, Claim::Approved), "{outcome:?}");
    agents::proposal(&mut *open, &under).await.unwrap();
    agents::activate_in(&mut open, &under).await.unwrap();
    agents::retire_in(&mut open, &gone).await.unwrap();
    ledger::record_cost_in(&mut open, &top_text, micros(1), "")
        .await
        .unwrap();
    ledger::delegate_in(&mut open, &top_text, &under_text, micros(10), "", None)
        .await
        .unwrap();
    ledger::record_simulated_pay_in(&mut open, &under_text, micros(1), "", None)
        .await
        .unwrap();
    ledger::give_back_in(&mut open, &under_text, &top_text, micros(8), "", None)
        .await
        .unwrap();
    approval::request_in(&mut open, &action.proposal(), DAY)
        .await
        .unwrap();
    let case = common::audit::case::Case::new(&["a"]);
    let request = common::audit::request(&case);
    audit::append_in(&mut open, &request, &Outcome::Done)
        .await
        .unwrap();
    open.commit().await.unwrap();
}

/// With a refusal of each kind still in place.
async fn use_registry_and_ledger(owner: &PgPool, gateway: &PgPool, steward: &PgPool) {
    let (boss, lead) = (uid("boss"), uid("lead"));
    agents::create_root(steward, &boss, true, tomorrow())
        .await
        .unwrap();
    let second = agents::create_root(steward, &uid("two"), true, tomorrow()).await;
    assert!(second.is_err(), "{second:?}");
    let expires = tomorrow() - Duration::from_secs(60);
    agents::propose_subordinate(gateway, &boss, &lead, expires)
        .await
        .unwrap();
    assert!(agents::chain(gateway, &lead).await.is_err());
    agents::proposal(gateway, &lead).await.unwrap();
    agents::activate(gateway, &lead).await.unwrap();
    let chain = agents::chain(gateway, &lead).await.unwrap();
    assert_eq!(chain.uids(), [boss.clone(), lead.clone()]);
    let line = agents::lineage(gateway, &lead).await.unwrap();
    assert_eq!(line, chain.uids());

    let peer = uid("peer");
    agents::propose_subordinate(gateway, &boss, &peer, expires)
        .await
        .unwrap();
    agents::activate(gateway, &peer).await.unwrap();

    let (boss_text, lead_text) = (agent::text("boss"), agent::text("lead"));
    let peer_text = agent::text("peer");
    ledger::set_cap(steward, micros(100)).await.unwrap();
    ledger::fund(owner, &boss_text, micros(100), "", None)
        .await
        .unwrap();
    ledger::delegate(gateway, &boss_text, &lead_text, micros(40), "", None)
        .await
        .unwrap();
    ledger::give_back(gateway, &lead_text, &boss_text, micros(10), "", None)
        .await
        .unwrap();
    assert_overdraws(ledger::record_cost(gateway, &lead_text, micros(31), "").await);
    ledger::record_cost(gateway, &lead_text, micros(30), "")
        .await
        .unwrap();
    ledger::record_simulated_pay(gateway, &boss_text, micros(5), "", None)
        .await
        .unwrap();
    assert!(
        ledger::fund(gateway, &boss_text, micros(1), "", None)
            .await
            .is_err()
    );
    let sideways = ledger::delegate(gateway, &lead_text, &peer_text, micros(1), "", None).await;
    assert!(sideways.is_err(), "{sideways:?}");
    for (account, held) in [
        (Account::Agent(&boss_text), 65),
        (Account::Agent(&lead_text), 0),
        (Account::Funding, -100),
    ] {
        assert_eq!(ledger::balance(gateway, account).await.unwrap(), held);
    }
    let spending = ledger::spending(gateway).await.unwrap();
    assert_eq!((spending.cap_micros, spending.spent_micros), (100, 30));
    assert_eq!(books::assert_balanced(owner).await, 5);

    let held = reservation::reserve(gateway, &boss_text, Token([1; 16]), micros(10))
        .await
        .unwrap();
    let spare = reservation::reserve(gateway, &boss_text, Token([2; 16]), micros(10))
        .await
        .unwrap();
    assert_eq!(reservation::open(steward, 10).await.unwrap().len(), 2);
    for (reservation, micro_usd) in [(held, 20), (spare, 0)] {
        let charge = Charge {
            micro_usd,
            model: Some("m".to_owned()),
            tokens: None,
        };
        reservation::settle(gateway, reservation, &charge)
            .await
            .unwrap();
    }
    let spending = ledger::spending(gateway).await.unwrap();
    assert_eq!(spending.spent_micros, 50);

    let dead = reservation::reserve(gateway, &boss_text, Token([3; 16]), micros(10))
        .await
        .unwrap();
    backdate(owner, dead.0, reservation::MIN_CLOSE_AGE * 2).await;
    assert_eq!(reservation::outstanding(steward, 1).await.unwrap().count, 1);
    let found = reservation::find(steward, dead).await.unwrap().unwrap();
    assert!(!found.settled);
    reservation::close(steward, dead, "drill").await.unwrap();
    let spending = ledger::spending(gateway).await.unwrap();
    assert_eq!(spending.spent_micros, 50);
    let more = Charge {
        micro_usd: 5,
        model: None,
        tokens: None,
    };
    reservation::record(gateway, spare, &more).await.unwrap();
    let spending = ledger::spending(gateway).await.unwrap();
    assert_eq!(spending.spent_micros, 55);

    agents::retire(steward, &boss).await.unwrap();
    assert!(agents::chain(gateway, &lead).await.is_err());
    let under_retired = agents::propose_subordinate(gateway, &lead, &uid("x"), expires).await;
    assert!(under_retired.is_err(), "{under_retired:?}");
}

async fn use_audit_log(gateway: &PgPool, auditor: &PgPool) {
    append(gateway).await;
    append(gateway).await;
    let head = assert_sound(auditor).await;
    // With an entry ahead of them for each agent retired with `boss`.
    assert_eq!(head.count, 5);
    let anchored = Anchor::new(head).unwrap();
    assert_eq!(audit::verify_from(auditor, &anchored).await.unwrap(), head);
    let since = std::time::UNIX_EPOCH;
    let listed = audit::forbidden_since(auditor, since, None).await.unwrap();
    assert!(listed.attempts.is_empty());
    let listed = audit::forbidden_after(auditor, None).await.unwrap();
    assert!(listed.attempts.is_empty());
    let asked = audit::forbidden_by_agent(auditor, since).await.unwrap();
    assert!(asked.agents.is_empty());
    let error = raw_insert(gateway, 99, &[0; 32], &[0; 32])
        .await
        .unwrap_err();
    assert_eq!(code(&error).as_deref(), Some("23514"), "{error}");
}

#[sqlx::test(migrations = false)]
async fn planted_names_reach_no_role_holders_stop(pool: PgPool) {
    run(&pool, PLANTED).await;
    let owner = session(&pool, SHADOWED).await;
    run_every_migration(&owner).await;
    let gateway = shadowed(&pool, "set role geekofio_gateway").await;
    let holder = shadowed(&pool, "set role geekofio_role_holder").await;

    let made = stop::stop(&holder, Some("drill")).await.unwrap();
    assert!(made.note_lost.is_none(), "{:?}", made.note_lost);
    assert_eq!(decide(&lease::read(&gateway).await), common::LAPSED);
    append(&gateway).await;

    assert!(
        !called(&pool).await,
        "a role holder's stop called a planted name"
    );
}

/// An allowance set, raised, read and rolled into a new month, and a reservation of an earlier
/// month settled.
async fn use_allowances(owner: &PgPool, gateway: &PgPool, steward: &PgPool, auditor: &PgPool) {
    let (waged, hand) = (uid("waged"), uid("hand"));
    let (waged_text, hand_text) = (agent::text("waged"), agent::text("hand"));
    agents::create_root(steward, &waged, false, tomorrow())
        .await
        .unwrap();
    ledger::set_cap(steward, micros(1_000_000)).await.unwrap();
    ledger::set_allowance(steward, &waged_text, 100)
        .await
        .unwrap();
    // A cap with an allowance to cover makes the balances again.
    ledger::set_cap(steward, micros(2_000_000)).await.unwrap();
    let expires = tomorrow() - Duration::from_secs(60);
    agents::propose_subordinate(gateway, &waged, &hand, expires)
        .await
        .unwrap();
    agents::activate(gateway, &hand).await.unwrap();
    let mut open = transaction(gateway).await.unwrap();
    ledger::delegate_in(&mut open, &waged_text, &hand_text, micros(40), "", None)
        .await
        .unwrap();
    let total = ledger::raise_allowance_in(&mut open, &hand_text, micros(40)).await;
    assert_eq!(total.unwrap(), 40);
    open.commit().await.unwrap();
    assert_eq!(ledger::allowance(gateway, &hand_text).await.unwrap(), 40);

    let held = reservation::reserve(gateway, &hand_text, Token([9; 16]), micros(10))
        .await
        .unwrap();
    backdate(owner, held.0, DAY * 40).await;
    run(
        owner,
        "update geekofio.spending_total set rolled = '-infinity'",
    )
    .await;
    ledger::roll_month(gateway).await.unwrap();
    let charge = Charge {
        micro_usd: 4,
        model: None,
        tokens: None,
    };
    reservation::settle(gateway, held, &charge).await.unwrap();
    let free = ledger::balance(gateway, Account::Agent(&hand_text)).await;
    assert_eq!(free.unwrap(), 40);
    append(gateway).await;
    assert_sound(auditor).await;
}

#[sqlx::test(migrations = false)]
async fn planted_names_reach_no_test_instances_mark(pool: PgPool) {
    run(&pool, PLANTED).await;
    let owner = session(&pool, SHADOWED).await;
    run_every_migration(&owner).await;
    let gateway = shadowed(&pool, "set role geekofio_gateway").await;
    let steward = shadowed(&pool, "set role geekofio_steward").await;

    instance::mark(&owner).await.unwrap();
    assert!(instance::is_test(&gateway).await.unwrap());
    assert!(instance::is_test(&steward).await.unwrap());
    assert_eq!(lease::expiry(&gateway).await.unwrap(), None);
    let all = Confirmations {
        legal_entity_exists: true,
        insured: true,
        may_lawfully_employ: true,
        results_published: true,
    };
    assert!(pilot::end(&steward, all).await.is_err());

    assert!(
        !called(&pool).await,
        "a mark or a refused end called a planted name"
    );
}
