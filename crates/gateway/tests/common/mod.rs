#![allow(dead_code)]

use std::collections::HashSet;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use geekofio_gateway::cedar_policy::{Context, Entities, Entity, EntityUid};
use geekofio_gateway::{ActionRequest, Decision, DenyReason, Engine};

pub const PERMIT_ALL: &str = "permit(principal, action, resource);";

pub fn uid(source: &str) -> EntityUid {
    source.parse().unwrap()
}

pub fn agent(id: &str) -> EntityUid {
    uid(&format!(r#"Agent::"{id}""#))
}

pub fn at(seconds: u64) -> SystemTime {
    UNIX_EPOCH + Duration::from_secs(seconds)
}

pub fn entity(uid: EntityUid, parents: &[EntityUid]) -> Entity {
    Entity::new_no_attrs(uid, HashSet::from_iter(parents.iter().cloned()))
}

pub fn store(entities: impl IntoIterator<Item = Entity>) -> Entities {
    Entities::from_entities(entities, None).unwrap()
}

pub struct Case {
    pub chain: Vec<EntityUid>,
    pub action: EntityUid,
    pub resource: EntityUid,
    pub context: Context,
    pub entities: Entities,
    pub now: SystemTime,
    pub lease_expires_at: SystemTime,
}

impl Case {
    pub fn new(chain: &[&str]) -> Self {
        let chain: Vec<_> = chain.iter().map(|id| agent(id)).collect();
        let resource = uid(r#"Repo::"octo-org/example""#);
        let entities = store(
            chain
                .iter()
                .chain([&resource])
                .map(|uid| entity(uid.clone(), &[])),
        );
        Self {
            chain,
            action: uid(r#"Action::"push""#),
            resource,
            context: Context::empty(),
            entities,
            now: at(100),
            lease_expires_at: at(200),
        }
    }

    pub fn decide(&self, engine: &Engine) -> Decision {
        engine.decide(&ActionRequest {
            chain: &self.chain,
            action: &self.action,
            resource: &self.resource,
            context: &self.context,
            entities: &self.entities,
            now: self.now,
            lease_expires_at: self.lease_expires_at,
        })
    }
}

pub const SCHEMA: &str = r#"
    entity Agent;
    entity Repo;
    action push appliesTo { principal: Agent, resource: Repo };
"#;

pub fn engine(permitted: &str, autonomous: &str) -> Engine {
    Engine::new(SCHEMA, permitted, autonomous).unwrap()
}

pub fn not_permitted(id: &str) -> Decision {
    Decision::Deny(DenyReason::NotPermitted {
        principal: agent(id),
    })
}

pub const OVERFLOW_SCHEMA: &str = r#"
    entity Agent;
    entity Repo;
    action push appliesTo {
        principal: Agent,
        resource: Repo,
        context: { size: Long }
    };
"#;

pub const OVERFLOWING_FORBID: &str = r#"
    permit(principal, action, resource);
    forbid(principal, action, resource)
    when { context.size + 9223372036854775807 > 0 };
"#;

pub fn overflow_case(chain: &[&str]) -> Case {
    let mut case = Case::new(chain);
    case.context = Context::from_json_value(serde_json::json!({ "size": 1 }), None).unwrap();
    case
}
