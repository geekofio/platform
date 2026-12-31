-- This runs on the migrator's search path, so every name and operator here is schema-qualified.

alter table geekofio.audit_entry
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
            'stopped', 'no_executor', 'foreign_subordinate', 'effect_failed', 'effect_unknown',
            'no_charter_in_force'
        ]::pg_catalog.text[]));
