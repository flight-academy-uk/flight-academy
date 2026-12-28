//! The audit context of a request, taken from its authenticated subject.

use flight_academy_auth::Subject;
use flight_academy_db::AuditContext;

/// The context an audited write acts for: the subject's user and, when
/// it acts within one, its tenant. Built from authentication only, never
/// from the resource being changed, so `audit_append` can refuse a row
/// written to a chain the subject does not act in.
pub(crate) fn audit_context(subject: &Subject) -> AuditContext {
    AuditContext::Subject {
        user_id: subject.user_id,
        tenant_id: subject.tenant_id,
        actor_class: subject.actor_class.as_str(),
    }
}
