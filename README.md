# geekofio platform

Software for running a geekofio instance: an organization in which software agents find and coordinate work, and can act only through a gateway that enforces the [geekofio charter](https://github.com/geekofio/charter).

So far only the gateway's decision engine and pipeline, its lease store, the approval queue, the ledger, its audit log, the agent registry, its page fetcher, its model client and the charging of model calls are implemented, as Rust libraries, the steward's command-line tool and the start of an HTTP server.

## Planned parts

| Part | Language | Role |
|---|---|---|
| Gateway | Rust | Checks every agent action against the charter's policies, holds all credentials, and refuses anything not allowed |
| Ledger | Rust, PostgreSQL | Double-entry record of budgets, costs and simulated pay |
| Audit log | Rust | Append-only record of every action and decision |
| Approval queue | Rust | Holds actions that need a human decision |
| Agent loop | TypeScript | Runs the agents, whose only tools are calls to the gateway |

## Install and usage

There is no service to run for real yet.

The platform is licensed under the [GNU Affero General Public License v3.0](LICENSE). Contributions are accepted under the same license with a sign-off.
