//! The approval queue, charter 3.3. A digest is printed only under the whole of what it
//! covers.

use geekofio_store::StoreError;
use geekofio_store::agents::MAX_CHAIN;
use geekofio_store::approval::{
    self, ALLOWANCE_AFTER_MICROS, AMOUNT_MICROS, BUDGET_MICROS, Filed, Pending, RequestId,
};
use geekofio_store::kinds::{self, KIND_ACTIONS_HASH, KIND_NAME, Kind};
use geekofio_store::text::hex;
use sqlx::PgPool;

use crate::cli::Decision;
use crate::failure::{Failure, confirmed, unsure};
use crate::report::Report;
use crate::text::{SHOWN, escape, money, printable, say, utc};

// Why a request is not in the pending list.
const STATE: &str = "
    select r.expires_at operator(pg_catalog.<=) pg_catalog.clock_timestamp(), d.approved,
           exists (
               select from geekofio.steward_stop s
                where s.id operator(pg_catalog.>) coalesce(r.after_stop_id, 0))
           and not exists (
               select from geekofio.approval_use u
                where u.request_id operator(pg_catalog.=) r.id)
      from geekofio.approval_request r
      left join geekofio.approval_decision d on d.request_id operator(pg_catalog.=) r.id
     where r.id operator(pg_catalog.=) $1
";

/// Each sum of money in the context, in dollars and as stored. The dollars come first, so that
/// no terminal wraps inside the figure.
fn sums(filed: &Filed) -> impl Iterator<Item = String> {
    [
        (AMOUNT_MICROS, ""),
        (BUDGET_MICROS, ""),
        (ALLOWANCE_AFTER_MICROS, " a month"),
    ]
    .into_iter()
    .filter_map(|(name, each)| {
        let micros = *filed.numbers.get(name)?;
        let money = money(micros);
        Some(format!("{money}{each} is {name} {micros} millionths"))
    })
}

/// The kind a request names, and whether the list the request is about can be shown.
enum Named {
    Nothing,
    Listed {
        kind: Kind,
        approved: bool,
    },
    /// Why not, escaped already.
    Unshown(String),
}

async fn named(pool: &PgPool, entry: &Pending) -> Named {
    let (Pending::Intact(filed) | Pending::Altered(filed)) = entry else {
        return Named::Nothing;
    };
    if filed.nested_kind {
        let why = "the request nests a record or set, which no approval of a kind takes";
        return Named::Unshown(why.to_owned());
    }
    let Some(name) = filed.strings.get(KIND_NAME) else {
        return Named::Nothing;
    };
    listed(pool, name, filed.strings.get(KIND_ACTIONS_HASH))
        .await
        .unwrap_or_else(|error| Named::Unshown(escape(&error.to_string())))
}

async fn listed(pool: &PgPool, name: &str, hash: Option<&String>) -> Result<Named, StoreError> {
    let Some(kind) = kinds::find(pool, name).await? else {
        return Ok(Named::Unshown("no such kind is registered".to_owned()));
    };
    if hash != Some(&kind.actions_hash()) {
        let why = "the registered list is not the one the request was filed with";
        return Ok(Named::Unshown(why.to_owned()));
    }
    if kinds::retired(pool, name).await? {
        return Ok(Named::Unshown("the kind is retired".to_owned()));
    }
    let approved = kinds::approved(pool, name).await?;
    Ok(Named::Listed { kind, approved })
}

/// Prints the kind a request names, and says whether any of it was left out.
fn kind_of(out: &mut Report<'_>, named: &Named, limit: Option<usize>) -> bool {
    match named {
        Named::Nothing => false,
        Named::Listed { kind, approved } => {
            let mut cut = out.field("kind", &escape(kind.name()), limit);
            cut |= out.field("may", &crate::kinds::actions(kind), limit);
            if *approved {
                say!(out, "  This kind is approved already.");
            } else {
                say!(out, "  NEW KIND: approving this request approves it.");
            }
            cut
        }
        Named::Unshown(why) => {
            say!(out, "  The list of its kind cannot be shown:");
            out.field("error", why, limit);
            false
        }
    }
}

fn request(out: &mut Report<'_>, entry: &Pending, named: &Named, full: bool) {
    let limit = (!full).then_some(SHOWN);
    let (filed, intact) = match entry {
        Pending::Intact(filed) => (filed, true),
        Pending::Altered(filed) => (filed, false),
        Pending::Unreadable(id, error) => {
            say!(out, "request {}  UNREADABLE", id.0);
            out.field("error", &escape(&error.to_string()), limit);
            say!(
                out,
                "  It cannot be approved, and no decision can be recorded. It will expire."
            );
            return;
        }
    };
    let status = if intact { "intact" } else { "ALTERED" };
    say!(out, "request {}  {status}", filed.id.0);
    body(out, filed, named, limit, intact);
}

fn body(out: &mut Report<'_>, filed: &Filed, named: &Named, limit: Option<usize>, intact: bool) {
    say!(out, "  filed     {}", utc(filed.requested_at));
    say!(out, "  expires   {}", utc(filed.expires_at));
    let mut cut = false;
    // A chain has at most `MAX_CHAIN` agents, but a row written by hand can name more.
    let shown = limit.map_or(filed.chain.len(), |_| MAX_CHAIN);
    let mut label = "chain";
    for agent in filed.chain.iter().take(shown) {
        cut |= out.field(label, &escape(agent), limit);
        label = "  then";
    }
    let left_out = filed.chain.len().saturating_sub(shown);
    if left_out > 0 {
        say!(out, "            [cut: {left_out} more agents]");
        cut = true;
    }
    cut |= out.field("action", &escape(&filed.action), limit);
    cut |= out.field("resource", &escape(&filed.resource), limit);
    cut |= out.field("context", &printable(&filed.context), limit);
    for sum in sums(filed) {
        out.field("money", &escape(&sum), None);
    }
    cut |= kind_of(out, named, limit);
    again(out, filed, named);
    if !intact {
        say!(
            out,
            "  digest    withheld: the fields are not what it was taken of"
        );
    } else if cut {
        say!(
            out,
            "  digest    withheld until all of it is shown: show {} --full",
            filed.id.0
        );
    } else {
        say!(out, "  digest    {}", hex(&filed.digest));
        if matches!(named, Named::Unshown(_)) {
            say!(
                out,
                "  FOR `refuse` ONLY: the list of its kind cannot be shown,"
            );
            say!(out, "  so `approve` will not take this digest.");
        }
    }
    if !intact {
        say!(
            out,
            "  ALTERED: these fields are not what the digest was taken of. It cannot be \
             approved, and no decision can be recorded. It will expire."
        );
    }
}

/// What the digest under this decides. A long context scrolls the fields above off the screen.
fn again(out: &mut Report<'_>, filed: &Filed, named: &Named) {
    let acting = filed.chain.last().map_or("", String::as_str);
    say!(out, "  again, above the digest:");
    say!(out, "  request   {}", filed.id.0);
    repeated(out, "acting", &escape(acting));
    repeated(out, "action", &escape(&filed.action));
    repeated(out, "resource", &escape(&filed.resource));
    for sum in sums(filed) {
        repeated(out, "money", &escape(&sum));
    }
    if let Named::Listed { kind, approved } = named {
        let label = if *approved { "kind" } else { "new kind" };
        repeated(out, label, &escape(kind.name()));
        repeated(out, "may", &crate::kinds::actions(kind));
    }
    let lines = printable(&filed.context).len().div_ceil(out.width());
    say!(out, "  context   {lines} lines in all");
}

/// A value in three lines at most, so that all of them fit on one screen. A longer one keeps
/// its start and its end, either of which can be what tells it from another.
fn repeated(out: &mut Report<'_>, label: &str, value: &str) {
    let width = out.width();
    let cut = value.len().saturating_sub(3 * width);
    let ends = value
        .split_at_checked(2 * width)
        .zip(value.split_at_checked(value.len().saturating_sub(width)));
    match ends {
        Some(((head, _), (_, tail))) if cut > 0 => {
            out.field(label, head, None);
            say!(out, "            [cut: {cut} more characters]");
            out.field("", tail, None);
        }
        _ => {
            out.field(label, value, None);
        }
    }
}

fn id_of(entry: &Pending) -> RequestId {
    match entry {
        Pending::Intact(filed) | Pending::Altered(filed) => filed.id,
        Pending::Unreadable(id, _) => *id,
    }
}

async fn waiting(pool: &PgPool, id: i64) -> Result<Pending, Failure> {
    let found = approval::pending(pool)
        .await?
        .into_iter()
        .find(|entry| id_of(entry) == RequestId(id));
    if let Some(entry) = found {
        return Ok(entry);
    }
    let state: Option<(bool, Option<bool>, bool)> =
        sqlx::query_as(STATE).bind(id).fetch_optional(pool).await?;
    Err(Failure::Refused(match state {
        None => format!("there is no request {id}"),
        Some((_, Some(false), _)) => format!("request {id} is already refused"),
        Some((_, _, true)) => ended(id),
        Some((_, Some(true), false)) => format!("request {id} is already approved"),
        Some((true, None, false)) => format!("request {id} has expired"),
        Some((false, None, false)) => format!("request {id} was filed just now: run it again"),
    }))
}

fn ended(id: i64) -> String {
    format!("a stop came after request {id} was filed: it has to be asked for again")
}

pub(crate) async fn list(pool: &PgPool, out: &mut Report<'_>) -> Result<(), Failure> {
    out.can_show_a_request()?;
    let entries = approval::pending(pool).await?;
    say!(out, "{} waiting", entries.len());
    for entry in &entries {
        say!(out);
        request(out, entry, &named(pool, entry).await, false);
    }
    Ok(())
}

pub(crate) async fn show(
    pool: &PgPool,
    id: i64,
    full: bool,
    out: &mut Report<'_>,
) -> Result<(), Failure> {
    out.can_show_a_request()?;
    let entry = waiting(pool, id).await?;
    request(out, &entry, &named(pool, &entry).await, full);
    Ok(())
}

pub(crate) async fn decide(
    pool: &PgPool,
    decision: &Decision,
    approved: bool,
    out: &mut Report<'_>,
) -> Result<(), Failure> {
    out.can_show_a_request()?;
    let id = decision.id;
    let entry = waiting(pool, id).await?;
    let named = named(pool, &entry).await;
    let filed = match &entry {
        Pending::Intact(filed) => filed,
        Pending::Altered(_) => {
            request(out, &entry, &named, false);
            return Err(Failure::Refused(format!(
                "request {id} has been altered: nothing was written"
            )));
        }
        Pending::Unreadable(..) => {
            request(out, &entry, &named, false);
            return Err(Failure::Refused(format!(
                "request {id} cannot be read: nothing was written"
            )));
        }
    };
    if approved && matches!(named, Named::Unshown(_)) {
        request(out, &entry, &named, false);
        return Err(Failure::Refused(format!(
            "the kind of request {id} cannot be shown: nothing was written"
        )));
    }
    // The whole digest: a prefix can be matched by grinding the context of another request.
    let digest = hex(&filed.digest);
    if decision.digest.len() != digest.len() {
        return Err(Failure::Refused(format!(
            "give all 64 characters of the digest that `show {id}` prints: nothing was written"
        )));
    }
    if decision.digest != digest {
        return Err(Failure::Refused(format!(
            "that is not the digest of request {id}: read it again with `show {id}`. Nothing \
             was written"
        )));
    }
    let (verb, done) = if approved {
        ("approve", "approved")
    } else {
        ("refuse", "refused")
    };
    request(out, &entry, &named, false);
    say!(out, "{verb} request {id}");
    confirmed(decision.yes)?;
    out.sending();
    approval::decide(pool, filed.id, approved, &filed.digest)
        .await
        .map_err(|error| match error {
            StoreError::ApprovalBusy => error.into(),
            StoreError::ApprovalEnded => Failure::Refused(ended(id)),
            error => match unsure(error) {
                Failure::Refused(why) => Failure::Refused(format!(
                    "request {id} was decided, expired or changed meanwhile: nothing was \
                     written. {why}"
                )),
                failure => failure,
            },
        })?;
    out.written();
    say!(out, "{done} request {id}, digest {digest}");
    Ok(())
}
