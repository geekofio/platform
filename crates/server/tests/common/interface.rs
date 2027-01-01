//! What the charter's `interface/openapi.yaml` says, read line by line. No YAML parser is in
//! the tree.

use std::fs;

const PINNED: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../charter/interface/openapi.yaml"
);
/// The charter's release 0.12.1, for as long as the pinned charter carries no interface.
const COPY: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/interface/openapi.yaml");

pub fn text() -> String {
    match (fs::read_to_string(PINNED), fs::read_to_string(COPY)) {
        (Ok(_), Ok(_)) => {
            panic!("the pinned charter carries the interface: delete tests/interface")
        }
        (Ok(text), Err(_)) | (Err(_), Ok(text)) => text,
        (Err(error), Err(_)) => panic!("no interface to read: {error}"),
    }
}

#[derive(Debug)]
pub struct Operation {
    pub id: String,
    pub method: String,
    pub path: String,
    block: String,
}

impl Operation {
    pub fn takes_no_token(&self) -> bool {
        self.block.contains("security: []")
    }

    pub fn is_an_agents(&self) -> bool {
        self.block.contains("security: [{agentToken: []}]")
    }

    pub fn is_any_roles(&self) -> bool {
        self.block.contains("Any person who holds a role")
    }
}

pub fn operations() -> Vec<Operation> {
    let text = text();
    let paths = text.split_once("\npaths:\n").unwrap().1;
    let paths = paths.split_once("\ncomponents:\n").unwrap().0;
    let mut operations: Vec<Operation> = Vec::new();
    let mut path = "";
    for line in paths.lines() {
        if let Some(named) = line.strip_prefix("  /") {
            path = named.strip_suffix(':').unwrap();
            continue;
        }
        let indent = line.len() - line.trim_start().len();
        if indent == 4 {
            let method = line.trim().strip_suffix(':').unwrap().to_ascii_uppercase();
            operations.push(Operation {
                id: String::new(),
                method,
                path: format!("/{path}"),
                block: String::new(),
            });
        } else if let Some(operation) = operations.last_mut() {
            if let Some(id) = line.strip_prefix("      operationId: ") {
                id.clone_into(&mut operation.id);
            }
            operation.block.push_str(line);
            operation.block.push('\n');
        }
    }
    operations
}

/// The closed list of reasons, each with the status its description gives it.
pub fn reasons() -> Vec<(String, u16)> {
    let text = text();
    let schema = text.split_once("\n    Reason:\n").unwrap().1;
    let (description, list) = schema.split_once("\n      enum:\n").unwrap();
    let status = |reason: &str| {
        let line = format!("- `{reason}` (");
        let after = description.split_once(&line).unwrap().1;
        after.split_once(')').unwrap().0.parse().unwrap()
    };
    list.lines()
        .map_while(|line| line.strip_prefix("        - "))
        .map(|reason| (reason.to_owned(), status(reason)))
        .collect()
}
