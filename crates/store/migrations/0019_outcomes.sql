-- This runs on the migrator's search path, so every name and operator here is schema-qualified.

-- `done` and `failed` say what became of a permitted action. A `failed` entry carries a reason
-- and a detail, as a `deny` one does.
alter table geekofio.audit_entry
    drop constraint audit_entry_outcome_known,
    add constraint audit_entry_outcome_known check (
        outcome operator(pg_catalog.=) 'allow'
        or outcome operator(pg_catalog.=) 'needs_approval'
        or outcome operator(pg_catalog.=) 'deny'
        or outcome operator(pg_catalog.=) 'done'
        or outcome operator(pg_catalog.=) 'failed'),
    drop constraint audit_entry_reason_only_for_deny,
    add constraint audit_entry_reason_for_deny_and_failed check (
        (reason is not null) operator(pg_catalog.=) (
            outcome operator(pg_catalog.=) 'deny'
            or outcome operator(pg_catalog.=) 'failed')),
    drop constraint audit_entry_detail_only_for_deny,
    add constraint audit_entry_detail_for_deny_and_failed check (
        (detail is not null) operator(pg_catalog.=) (
            outcome operator(pg_catalog.=) 'deny'
            or outcome operator(pg_catalog.=) 'failed')),
    drop constraint audit_entry_reason_known,
    add constraint audit_entry_reason_known check (
        reason operator(pg_catalog.=) any (array[
            'lease_lapsed', 'empty_chain', 'invalid_request', 'invalid_entities',
            'missing_entity', 'unreadable_value', 'evaluation_error', 'not_permitted',
            'context_too_deep', 'context_too_large', 'context_extension', 'invalid_context',
            'entity_too_deep', 'entity_extension', 'invalid_identifier', 'invalid_amount',
            'unknown_agent', 'proposed_agent', 'retired_agent', 'expired_agent',
            'registry_unreadable', 'registry_refused', 'ledger_unreadable',
            'foreign_proposal', 'over_budget', 'overtaken',
            'unclaimed', 'lease_unreadable', 'forbidden_action', 'forbidden_permitted',
            'stopped', 'no_executor', 'foreign_subordinate', 'effect_failed', 'effect_unknown'
        ]::pg_catalog.text[]));
