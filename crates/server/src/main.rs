//! `geekofiod`, one process for each of the interface's two base URLs.

#![forbid(unsafe_code)]

use std::ffi::OsString;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;

use clap::{Args, Parser, Subcommand};
use geekofio_connect as connect;
use geekofio_server::auth::{Digest, People};
use geekofio_server::{StartError, listen, start};

const GATEWAY_URL: &str = "GEEKOFIO_GATEWAY_DATABASE_URL";
const HOLDER_URL: &str = "GEEKOFIO_ROLE_HOLDER_DATABASE_URL";
const OWNER_URL: &str = "GEEKOFIO_OWNER_DATABASE_URL";
const LEASE_HOLDER_DIGEST: &str = "GEEKOFIO_LEASE_HOLDER_TOKEN_SHA256";
const ROLE_HOLDER_DIGEST: &str = "GEEKOFIO_ROLE_HOLDER_TOKEN_SHA256";

/// The geekofio gateway's HTTP server.
#[derive(Parser)]
#[command(name = "geekofiod")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Args)]
struct Listen {
    /// The address and port to listen on.
    #[arg(long)]
    listen: SocketAddr,
    /// The PEM certificate chain. Without it plain HTTP is served, on loopback only.
    #[arg(long, requires = "tls_key")]
    tls_cert: Option<PathBuf>,
    /// The PEM private key.
    #[arg(long, requires = "tls_cert")]
    tls_key: Option<PathBuf>,
    /// The PEM bundle to check a database on another machine against.
    #[arg(long)]
    root_certificates: Option<PathBuf>,
    /// A mode 0600 file with the gateway login's database URL, in place of
    /// GEEKOFIO_GATEWAY_DATABASE_URL.
    #[arg(long)]
    gateway_url_file: Option<PathBuf>,
    /// A test instance's tokens, as a mode 0600 file of two lines, each a name of
    /// GEEKOFIO_LEASE_HOLDER_TOKEN_SHA256 or GEEKOFIO_ROLE_HOLDER_TOKEN_SHA256, `=` and the
    /// token's SHA-256 in hex. The two variables serve as well.
    #[arg(long)]
    token_digest_file: Option<PathBuf>,
}

#[derive(Subcommand)]
enum Command {
    /// Serve the agents' base URL.
    Agents {
        #[command(flatten)]
        listen: Listen,
    },
    /// Serve the people's base URL.
    People {
        #[command(flatten)]
        listen: Listen,
        /// A mode 0600 file with the role holder login's database URL, in place of
        /// GEEKOFIO_ROLE_HOLDER_DATABASE_URL.
        #[arg(long)]
        role_holder_url_file: Option<PathBuf>,
    },
    /// Create a new store.
    Migrate {
        /// Mark it as a test instance's, which cannot be undone.
        #[arg(long, required = true)]
        test_instance: bool,
        /// A mode 0600 file with the database owner's URL, in place of
        /// GEEKOFIO_OWNER_DATABASE_URL.
        #[arg(long)]
        url_file: Option<PathBuf>,
        #[arg(long)]
        root_certificates: Option<PathBuf>,
    },
}

fn refused(why: impl Into<String>) -> StartError {
    StartError::Refused(why.into())
}

fn variable(name: &str) -> Result<Option<String>, StartError> {
    std::env::var_os(name)
        .map(OsString::into_string)
        .transpose()
        .map_err(|_| refused(format!("{name} is not text")))
}

/// The two people's digests, from the file or from the environment, or neither.
fn digests(file: Option<&Path>) -> Result<Option<People>, StartError> {
    let mut held = [
        (LEASE_HOLDER_DIGEST, variable(LEASE_HOLDER_DIGEST)?),
        (ROLE_HOLDER_DIGEST, variable(ROLE_HOLDER_DIGEST)?),
    ];
    if let Some(file) = file {
        if held.iter().any(|(_, value)| value.is_some()) {
            return Err(refused(
                "give the digests in the file or the environment, not both",
            ));
        }
        let text = connect::private("--token-digest-file", file)?;
        let lines = text.lines().map(str::trim).filter(|line| !line.is_empty());
        for line in lines {
            let unreadable = || refused("a line of the digest file cannot be read");
            let (name, value) = line.split_once('=').ok_or_else(unreadable)?;
            let slot = held.iter_mut().find(|slot| slot.0 == name);
            let slot = slot
                .filter(|slot| slot.1.is_none())
                .ok_or_else(unreadable)?;
            slot.1 = Some(value.to_owned());
        }
    }
    let [(_, lease_holder), (_, role_holder)] = held;
    let parse =
        |hex: &str| Digest::parse(hex).ok_or_else(|| refused("a token digest is 64 hex digits"));
    match (lease_holder, role_holder) {
        (None, None) => Ok(None),
        (Some(lease_holder), Some(role_holder)) => {
            People::new(parse(&lease_holder)?, parse(&role_holder)?)
                .map(Some)
                .ok_or_else(|| refused("the two token digests are equal"))
        }
        _ => Err(refused("give both token digests or neither")),
    }
}

fn url(flag: &str, file: Option<&Path>, name: &str) -> Result<String, StartError> {
    Ok(connect::url(flag, file, name, std::env::var_os(name))?)
}

async fn serve(server: geekofio_server::Server, listen: &Listen) -> Result<(), StartError> {
    let tls = match (&listen.tls_cert, &listen.tls_key) {
        (Some(certificate), Some(key)) => Some(listen::tls(certificate, key)?),
        _ => None,
    };
    let listener = listen::bind(listen.listen, tls.is_some()).await?;
    let address = listener
        .local_addr()
        .map_err(|_| refused("cannot tell the address listened on"))?;
    eprintln!("geekofiod: listening on {address}");
    listen::serve(Arc::new(server), listener, tls).await;
    Ok(())
}

async fn run(command: Command) -> Result<(), StartError> {
    match command {
        Command::Agents { listen } => {
            let people = digests(listen.token_digest_file.as_deref())?;
            let file = listen.gateway_url_file.as_deref();
            let gateway = url("--gateway-url-file", file, GATEWAY_URL)?;
            let roots = listen.root_certificates.as_deref();
            let server = start::agents(&gateway, roots, people).await?;
            serve(server, &listen).await
        }
        Command::People {
            listen,
            role_holder_url_file,
        } => {
            let people = digests(listen.token_digest_file.as_deref())?;
            let file = role_holder_url_file.as_deref();
            let holder = url("--role-holder-url-file", file, HOLDER_URL)?;
            let file = listen.gateway_url_file.as_deref();
            let gateway = url("--gateway-url-file", file, GATEWAY_URL)?;
            let roots = listen.root_certificates.as_deref();
            let server = start::people(&holder, &gateway, roots, people).await?;
            serve(server, &listen).await
        }
        Command::Migrate {
            test_instance: _,
            url_file,
            root_certificates,
        } => {
            let owner = url("--url-file", url_file.as_deref(), OWNER_URL)?;
            start::migrate_test_instance(&owner, root_certificates.as_deref()).await
        }
    }
}

#[tokio::main]
async fn main() -> ExitCode {
    let cli = match Cli::try_parse() {
        Ok(cli) => cli,
        // clap quotes the arguments it refuses, and one of them may be a secret.
        Err(error) if error.use_stderr() => {
            eprintln!("geekofiod: the arguments cannot be read: see --help");
            return ExitCode::from(2);
        }
        Err(help) => {
            let _ = help.print();
            return ExitCode::SUCCESS;
        }
    };
    match run(cli.command).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("geekofiod: {error}");
            ExitCode::FAILURE
        }
    }
}
