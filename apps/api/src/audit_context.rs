//! The audit context of a request, taken from its authenticated subject.

use flight_academy_auth::{ActorClass, Subject};
use flight_academy_db::{AuditContext, Chain};

/// The context an audited write acts for: the subject's user and, when
/// it acts within one, its tenant. Built from authentication only, never
/// from the resource being changed, so `audit_append` can refuse a row
/// written to a chain the subject does not act in. A system-class
/// subject acts as the system, with no user context.
pub(crate) fn audit_context(subject: &Subject) -> AuditContext {
    match subject.actor_class {
        ActorClass::System => AuditContext::System,
        ActorClass::Member | ActorClass::Staff => AuditContext::Subject {
            user_id: subject.user_id,
            tenant_id: subject.tenant_id,
            actor_class: subject.actor_class.as_str(),
        },
    }
}

/// The chain a subject's own events go to: a member's tenant chain when
/// it acts in one, otherwise the subject's user chain. Staff never write
/// to a tenant chain; staff actions belong on the platform chain
/// (ADR-010 §E), which the staff plane writes.
pub(crate) fn own_chain(subject: &Subject) -> Chain {
    match (subject.actor_class, subject.tenant_id) {
        (ActorClass::Member, Some(tenant_id)) => Chain::Tenant(tenant_id),
        _ => Chain::User(subject.user_id),
    }
}
