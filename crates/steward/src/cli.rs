use std::path::PathBuf;
use std::time::{Duration, SystemTime};

use clap::{Args, Parser, Subcommand};
use geekofio_audit::Head;

use crate::{parse, pilot};

/// The steward's tool for a geekofio instance.
///
/// The database URL is read from GEEKOFIO_STEWARD_DATABASE_URL or from --url-file, never from
/// an argument. The login must be allowed to `set role geekofio_steward`, or for `schema` to
/// `set role geekofio_auditor`. `stop` also takes a login that can only
/// `set role geekofio_role_holder`. Its password comes only from the URL: .pgpass and PGPASSWORD
/// are ignored.
///
/// A database on another machine is reached only with full TLS verification.
///
/// A command that writes says what it will do, and does it only with --yes.
///
/// Exit codes:
///   0  done. For `stop`, the system was read back as stopped. A check-in, a resume, an
///      `allowance set` or a `cap set` that committed exits 0 even if reading it back fails, and says so on
///      standard error.
///   1  refused, or a write without --yes: nothing was written.
///   2  usage: nothing was written.
///   3  the database could not be reached or trusted. A write that was being sent may or may
///      not have happened, and the message says so: check before running it again.
///   4  `stop` only: not confirmed stopped. Run `stop` again, which is harmless.
///   5  a fault in the tool itself. A write already sent may or may not have happened.
///   6  `schema check` only: the database's protections differ from this release's.
#[derive(Debug, Parser)]
#[command(name = "geekofio-steward", verbatim_doc_comment)]
pub(crate) struct Cli {
    /// Read the database URL from this file, which only its owner may be able to read.
    #[arg(long, global = true, value_name = "PATH")]
    pub url_file: Option<PathBuf>,

    /// A PEM bundle of root certificates to check the server against. The system's roots stay
    /// trusted beside it. A database on another machine needs it.
    #[arg(long, global = true, value_name = "PATH")]
    pub root_certificates: Option<PathBuf>,

    #[command(subcommand)]
    pub command: Command,
}

#[derive(Debug, Subcommand)]
pub(crate) enum Command {
    /// The lease, the last stop, the requests waiting, the audit log, spending against the cap,
    /// forbidden attempts since the last check-in and the root agents' balances.
    Status,
    /// Hold the lease for this long from now. A shorter time than what is left shortens it.
    ///
    /// --resume and --shorten are judged on the lease as read just before the write.
    CheckIn {
        /// Days, hours and minutes, such as 7d, 12h or 1d6h30m. At most 7d (charter 3.5).
        #[arg(long = "for", value_name = "DURATION", value_parser = parse::period)]
        period: Duration,
        /// Check in although the lease has lapsed. A stopped system takes `resume` first.
        #[arg(long)]
        resume: bool,
        /// Check in although the lease would then end sooner than it does now.
        #[arg(long)]
        shorten: bool,
        /// Write it.
        #[arg(long)]
        yes: bool,
    },
    /// Stop the system at once. The gateway refuses every action until `resume` and a check-in.
    Stop {
        /// Why, on one line of at most 500 characters.
        #[arg(long)]
        note: Option<String>,
        /// Write it.
        #[arg(long)]
        yes: bool,
    },
    /// End a stop, after reviewing it. It does not check in.
    Resume {
        /// The number `status` gives the stop.
        id: i64,
        /// The count of stops recorded that `status` gave with it.
        #[arg(long)]
        seen: i64,
        /// What the review found, on one line of at most 1000 characters.
        #[arg(long)]
        reason: String,
        /// Write it.
        #[arg(long)]
        yes: bool,
    },
    /// The requests waiting for a decision, oldest first.
    Pending,
    /// One waiting request.
    Show {
        id: i64,
        /// Cut nothing short.
        #[arg(long)]
        full: bool,
    },
    /// Approve a request.
    Approve(Decision),
    /// Refuse a request.
    Refuse(Decision),
    /// The agents and whether each may act.
    Agents {
        #[command(subcommand)]
        command: Option<AgentsCommand>,
    },
    /// The kinds of agent a person has approved.
    Kinds {
        #[command(subcommand)]
        command: KindsCommand,
    },
    /// What a root agent may spend each month.
    Allowance {
        #[command(subcommand)]
        command: AllowanceCommand,
    },
    /// The monthly spending cap.
    Cap {
        #[command(subcommand)]
        command: CapCommand,
    },
    /// The reservations held for model calls that are not settled, oldest first.
    Reservations {
        #[command(subcommand)]
        command: Option<ReservationsCommand>,
    },
    /// Whether the pilot has ended (charter 3.4), and the record that says so.
    Pilot {
        #[command(subcommand)]
        command: PilotCommand,
    },
    /// Which release of the charter is in force.
    Charter {
        #[command(subcommand)]
        command: CharterCommand,
    },
    /// Attempts at forbidden actions, since the last check-in unless told otherwise.
    Flagged(Flagged),
    /// The audit log.
    Audit {
        #[command(subcommand)]
        command: AuditCommand,
    },
    /// Whether the database's protections are the ones this release ships.
    ///
    /// A clean result means the protections match the release at the moment of the check, and
    /// says nothing about data already changed.
    Schema {
        #[command(subcommand)]
        command: SchemaCommand,
    },
}

#[derive(Debug, Subcommand)]
pub(crate) enum SchemaCommand {
    /// Compare the live database with the release, and list each difference.
    ///
    /// A clean result means the protections match the release at the moment of the check, and
    /// says nothing about data already changed.
    Check,
    /// Print the live database's inventory.
    Show,
    /// Print the SHA-256 of the release's inventory and of the live one.
    Fingerprint,
}

#[derive(Debug, Args)]
pub(crate) struct Decision {
    /// The number `pending` gives the request.
    pub id: i64,
    /// All 64 characters of the digest that `show` prints for the request.
    #[arg(long)]
    pub digest: String,
    /// Write it.
    #[arg(long)]
    pub yes: bool,
}

#[derive(Debug, Subcommand)]
pub(crate) enum AgentsCommand {
    /// Register an agent with no parent.
    CreateRoot(NewRoot),
    /// Retire a root agent and every agent below it, and return what they have free. This
    /// cannot be undone.
    Retire {
        /// A root agent's name, as given to `agents create-root`.
        #[arg(value_parser = parse::name)]
        name: String,
        /// Write it.
        #[arg(long)]
        yes: bool,
    },
}

#[derive(Debug, Subcommand)]
pub(crate) enum KindsCommand {
    /// Each approved and each retired kind with its actions, which is the public list
    /// (charter 2.11).
    List,
    /// Retire a kind that no active agent has. Nothing is created under it again, and its name
    /// is never used again. This cannot be undone.
    Retire {
        /// The kind's name.
        #[arg(value_parser = parse::name)]
        name: String,
        /// Write it.
        #[arg(long)]
        yes: bool,
    },
}

#[derive(Debug, Args)]
pub(crate) struct NewRoot {
    /// ASCII letters, digits, `.`, `_` and `-`, at most 64.
    #[arg(value_parser = parse::name)]
    pub name: String,
    /// The last day the agent may act, as YYYY-MM-DD in UTC.
    #[arg(long, value_name = "DATE", value_parser = parse::last_day)]
    pub expires: SystemTime,
    #[arg(long)]
    pub orchestrator: bool,
    /// The agent's kind, named as an agent is. Creating the agent approves the kind.
    #[arg(long, value_name = "NAME", value_parser = parse::name)]
    pub kind: String,
    /// What an agent of the kind may do, such as readTask,writeTask. A registered kind takes
    /// its own list and no other.
    #[arg(long, value_delimiter = ',', required = true, value_parser = parse::action)]
    pub actions: Vec<String>,
    /// Write it.
    #[arg(long)]
    pub yes: bool,
}

#[derive(Debug, Subcommand)]
pub(crate) enum AllowanceCommand {
    /// Set a root agent's monthly allowance, which renews each month from the spending cap.
    ///
    /// It applies to this month at once, less what the agent and those below it have spent.
    /// Unspent room does not carry over. A lower amount takes the rest back, and 0 withdraws
    /// the allowance. A raise is refused if the root agents' allowances would pass the cap.
    Set {
        /// A root agent's name, as given to `agents create-root`.
        #[arg(value_parser = parse::name)]
        agent: String,
        /// Dollars a month, with at most two decimal places, such as 25 or 25.50, or 0.
        #[arg(value_parser = parse::allowance, allow_negative_numbers = true)]
        amount: i64,
        /// Write it.
        #[arg(long)]
        yes: bool,
    },
}

#[derive(Debug, Subcommand)]
pub(crate) enum CapCommand {
    /// The cap, what this month has spent and what is left.
    Show,
    /// Cap each month's cost from now on. At most 300.00.
    Set {
        /// Dollars, with at most two decimal places, such as 25 or 25.50.
        #[arg(value_parser = parse::cap, allow_negative_numbers = true)]
        amount: i64,
        /// Write it.
        #[arg(long)]
        yes: bool,
    },
}

#[derive(Debug, Subcommand)]
pub(crate) enum ReservationsCommand {
    /// Settle a dead reservation at no cost, to free what it holds. Only one at least 6h old.
    ///
    /// A cost is charged later only if a running process reports it, so a call the provider
    /// billed to a process that is gone is never counted.
    ///
    /// If the call turns out to be alive and the freed room has been spent, the month can end
    /// over the cap.
    Close {
        /// The number `reservations` gives it.
        id: i64,
        /// Why the call will never be settled, on one line of at most 1000 characters.
        #[arg(long)]
        reason: String,
        /// Write it.
        #[arg(long)]
        yes: bool,
    },
}

#[derive(Debug, Subcommand)]
pub(crate) enum CharterCommand {
    /// The latest record, who made it, and whether this build carries its policies.
    Status,
    /// Record that a release of the charter is in force.
    ///
    /// The checkout must be at the release's tag, with its policy files unchanged. The record is
    /// kept for good, and a later one takes its place. While it is the latest, a gateway with
    /// other policy files refuses every call.
    Adopt {
        /// The release's tag, such as v1.2.3.
        #[arg(long, value_parser = parse::release_tag)]
        version: String,
        /// The charter's git checkout, instead of the one this program was built from.
        #[arg(long, value_name = "DIRECTORY")]
        checkout: Option<PathBuf>,
        /// Write it.
        #[arg(long)]
        yes: bool,
    },
}

#[derive(Debug, Subcommand)]
pub(crate) enum PilotCommand {
    /// Whether the pilot has ended, when, and who recorded it.
    Status,
    /// Record that the pilot has ended. This cannot be undone.
    ///
    /// Each of the four gates takes its own flag. Recording it changes no permission today,
    /// because nothing is gated on the record yet. A later version may permit agents real
    /// payments, contracts and outside messages once it is recorded.
    End {
        #[command(flatten)]
        gates: Gates,
        /// Write it.
        #[arg(long)]
        yes: bool,
    },
}

#[derive(Debug, Args)]
pub(crate) struct Gates {
    #[arg(long, help = format!("Confirm that {}.", pilot::ENTITY))]
    pub legal_entity_exists: bool,
    #[arg(long, help = format!("Confirm that {}.", pilot::INSURED))]
    pub insured: bool,
    #[arg(long, help = format!("Confirm that {}.", pilot::EMPLOY))]
    pub can_lawfully_employ: bool,
    #[arg(long, help = format!("Confirm that {}.", pilot::RESULTS))]
    pub results_published: bool,
}

#[derive(Debug, Args)]
pub(crate) struct Flagged {
    /// The attempts older than this sequence number, newest first.
    #[arg(long, value_name = "SEQUENCE", conflicts_with = "after")]
    pub before: Option<u64>,
    /// The attempts newer than this sequence number, oldest first, whenever they were made.
    #[arg(long, value_name = "SEQUENCE", conflicts_with = "since")]
    pub after: Option<u64>,
    /// Look back to this time, such as 2027-01-31T09:00:00Z.
    #[arg(long, value_name = "TIME", value_parser = parse::moment)]
    pub since: Option<SystemTime>,
}

#[derive(Debug, Subcommand)]
pub(crate) enum AuditCommand {
    /// Check the log, and print its head to keep somewhere else.
    Verify {
        /// A head kept earlier, the whole line in quotes. The log must still begin with it.
        #[arg(long, value_name = "HEAD LINE", value_parser = parse::head)]
        from: Option<Head>,
    },
}
