# Architecture Decision Records

This directory contains the Architecture Decision Records (ADRs) for Flight Academy. Each ADR captures a single significant decision, the context that led to it, and the consequences (positive, negative, neutral) that follow.

ADRs are reviewed via the [governance process](../../GOVERNANCE.md#architectural) and merged with status `Accepted`. They are not rewritten — superseded ADRs are linked to the new ADR that replaces them and remain as historical record.

## Index

| # | Title | Status | Date |
| --- | --- | --- | --- |
| [ADR-001](ADR-001-platform.md) | Platform architecture — API style, components, ABAC, envelope encryption, no telemetry, safety/MOR | Accepted | 2026-05-28 |
| [ADR-002](ADR-002-release-deployment.md) | Release and deployment — two repos, ghcr+ECR, Flux + Flagger, canary, install pattern, embedded-static | Accepted | 2026-05-28 |
| [ADR-003](ADR-003-db-migrations.md) | Database migration discipline — forward-only, expand-contract, Migration Job, schema validation in CI | Accepted | 2026-05-28 |
| [ADR-004](ADR-004-defence-in-depth.md) | Defence in depth — billing-attack circuit breaker, rate limiting, audit log, honeypots | Accepted | 2026-05-28 |
| [ADR-005](ADR-005-workspace-layout.md) | Workspace and crate layout — `flight-academy-*` crates, `apps/` binaries, `fa-*` reconciliation | Accepted | 2026-05-29 |
| [ADR-006](ADR-006-api-contract.md) | API contract conventions — code-first OpenAPI pipeline, versioning, addressing, idempotency, errors, webhooks | Accepted | 2026-05-29 |
| [ADR-007](ADR-007-sync-filtering-deletion.md) | Incremental sync, list filtering, and deletion semantics — `updated_since` feed, curated filters, soft-delete tombstones, delete-vs-erase | Accepted | 2026-05-29 |
| [ADR-008](ADR-008-data-sharing-posture.md) | API data-sharing posture and scope model — integration-first, minimisation-first; gated bulk sync; special-category never leaves | Accepted | 2026-05-29 |
| [ADR-009](ADR-009-event-streams-and-retention.md) | Domain-event streams, audit scope, and retention — three stores + webhook dispatcher; sensitive Permits + every Deny; per-tenant chains; monthly partitioning; tiered Parquet cold storage | Accepted | 2026-05-29 |
| [ADR-010](ADR-010-platform-operator-access.md) | Platform-operator / staff cross-tenant access — separate internal surface; ABAC `Subject.actor_class=Staff`; just-in-time time-boxed justified break-glass; hardware passkey + corporate IdP; platform-chain audit; disabled on self-host | Accepted | 2026-05-29 |
| [ADR-011](ADR-011-user-consent-grant.md) | User-consent grant flow — OAuth 2.1 + PKCE; user-owned data scopes; short JWT + opaque rotating refresh; consent UX; revocation; app is GDPR Art. 28 processor | Accepted | 2026-05-29 |
| [ADR-012](ADR-012-cross-tenant-dek-erasure.md) | Cross-tenant DEK assignment & erasure semantics — controller-owner rule; opaque cross-controller references; dangling-pseudonym on erasure; new `resource.reference-erased` event | Accepted | 2026-05-29 |
| [ADR-013](ADR-013-auth-keys.md) | Auth keys and signing infrastructure — two key universes (session per plane, artefact per controller); Ed25519; `kid` rotation; KMS in hosted, `age`/HKDF on self-host; JWKS publication | Accepted | 2026-06-02 |
| [ADR-014](ADR-014-frontend-architecture.md) | Frontend architecture — two SvelteKit codebases (tenant + staff) + one Flutter; shared `apps/web-ui` primitives; design tokens as web↔mobile bridge; embedded-static handshake; wrapped generated clients | Superseded by [ADR-020](ADR-020-mash-frontend-architecture.md) | 2026-06-02 |
| [ADR-015](ADR-015-csp-static-build.md) | CSP and static-build reconciliation — hash-based CSP for static surface; per-request nonce for sensitive routes; per-request nonce + `'strict-dynamic'` for staff plane; inline-style attributes denied | Accepted | 2026-06-02 |
| [ADR-016](ADR-016-compliance-baseline.md) | Compliance baseline and certification commitments — applicable-by-law (UK CAA, EASA, ICAO, UK/EU GDPR); design-aligned (Cyber Essentials Plus, ISO 27001 + 27018, SOC 2, WCAG 2.2 AA); operating standards; explicit out-of-scope (DO-178C, FedRAMP, HIPAA, NIS2); self-host accountability split | Accepted | 2026-06-02 |
| [ADR-017](ADR-017-outbound-http-ssrf.md) | Outbound HTTP and SSRF posture — single `OutboundHttpClient` chokepoint with scheme/IP/redirect/timeout policy; DNS-rebinding closed by connect-time re-resolution; NetworkPolicy denies pod egress to private + metadata ranges; AWS IMDSv2 enforced; refines [ADR-004](ADR-004-defence-in-depth.md), extends [ADR-001 §E](ADR-001-platform.md) | Accepted | 2026-06-03 |
| [ADR-018](ADR-018-openapi-emission-format.md) | OpenAPI emission format — JSON at `docs/api/openapi.json` via `to_pretty_json()`; drops `unsafe-libyaml-norway` transitive; refines [ADR-005 §E](ADR-005-workspace-layout.md) and [ADR-006 §A](ADR-006-api-contract.md) (path-only); preserves swap-back path if a safe YAML emitter materialises | Accepted | 2026-06-04 |
| [ADR-019](ADR-019-white-label-runtime.md) | White-label runtime — saved tenant brand served as immutable content-hashed CSS asset via `<link>` to Host-keyed `/api/v1/tenant/brand.css` (302 to immutable URL); editor preview is JS CSSOM mutation on nonce-CSP sensitive route; scope bounded to brand primary/accent/surface-tint with aviation safety carve-outs; refines [ADR-014 §F](ADR-014-frontend-architecture.md) brand injection mechanism; composes with [ADR-015 §B/§C/§E](ADR-015-csp-static-build.md) without widening CSP | Accepted | 2026-06-08 |
| [ADR-020](ADR-020-mash-frontend-architecture.md) | Frontend architecture — Maud + HTMX + Alpine + Tailwind on Axum, CloudFront edge with ACM wildcard cert + WAF; single Rust binary serves JSON API and HTML surface in parallel; static/dynamic split (prerendered marketing, SSR per-user, SSE real-time); aviation safety carve-outs (MOR/AOG/ADD/dispatch/magic-link) MUST work no-JS and are CI-enforced; supersedes [ADR-014](ADR-014-frontend-architecture.md); refines [ADR-001 §F](ADR-001-platform.md), [ADR-002 §H](ADR-002-release-deployment.md), [ADR-005](ADR-005-workspace-layout.md), [ADR-015 §B/§C/§E](ADR-015-csp-static-build.md), [ADR-019 §E](ADR-019-white-label-runtime.md) | Accepted | 2026-06-08 |
| [ADR-021](ADR-021-cdn-front-door.md) | CDN front-door + origin runtime contract — Cloudflare provides DNS + CDN + WAF + L3/L4 DDoS at the edge; origin substrate is defined by interfaces (k3s, Cilium CNI + host networking, Istio ambient, CNPG, S3-compatible object store, cert-manager) not by vendor; ADR-001 §A's vendor-specific origin references read as instances of the runtime contract; specific provider selection lives in infra-repo runbooks; refines [ADR-001 §A](ADR-001-platform.md), [ADR-019 §B](ADR-019-white-label-runtime.md), [ADR-020 §H](ADR-020-mash-frontend-architecture.md) | Accepted | 2026-06-11 |
| [ADR-022](ADR-022-pluggable-aead.md) | Pluggable AEAD selection — three AEADs ship in `flight-academy-store` (AES-256-GCM-SIV default, ChaCha20-Poly1305, AES-256-GCM) behind a common `AeadCipher` trait; per-ciphertext algorithm-tag byte enables forward migration without schema change; AAD binds ciphertext to `record_kind:record_id:column`; CSPRNG nonces; refines [ADR-001 §D](ADR-001-platform.md) AEAD choice | Accepted | 2026-06-18 |
| [ADR-023](ADR-023-dek-lifecycle-rotation.md) | DEK lifecycle, versioning, and rotation — wrapped DEK per `(controller, record_kind, version)` in `tenant_dek_wrappings` / `user_dek_wrappings` tables; envelope format bump to carry `dek_version`; rotation as INSERT-new + UPDATE-retire + chunked sweep + DELETE shred; KEK rotation is row-rewrap with data untouched; eager DEK generation at controller create; refines [ADR-001 §D](ADR-001-platform.md) storage shape and [ADR-022 §B](ADR-022-pluggable-aead.md) envelope format | Accepted | 2026-06-19 |
| [ADR-028](ADR-028-single-aead-at-v0-1.md) | One AEAD implementation at v0.1 - AES-256-GCM-SIV only, ChaCha20-Poly1305 and AES-256-GCM kept as reserved IDs, no per-deployment choice; the cipher trait takes a 32-byte key, each data AAD field is length-prefixed, random bytes come from the OS through `getrandom`; refines [ADR-022 §A/§C/§D/§E/§G](ADR-022-pluggable-aead.md), [ADR-023 §B/§C](ADR-023-dek-lifecycle-rotation.md) and [ADR-001 §D](ADR-001-platform.md) | Proposed | 2026-12-27 |
| [ADR-032](ADR-032-request-ids-and-distributed-tracing.md) | Request IDs and distributed tracing - the request ID is the W3C trace ID, created by the first HTTP hop we operate and never by the client; client trace headers stripped at the edge; the application trusts `traceparent` only from the gateway; OTLP export only when the operator configures an endpoint; refines [ADR-004 §B](ADR-004-defence-in-depth.md) | Accepted | 2026-11-22 |
| [ADR-033](ADR-033-responses-do-not-disclose-existence.md) | Responses do not disclose existence - `404` for anything the caller cannot see, with the same body whether it exists or not; visibility applied inside the loading query so timing matches; `403` only for a visible resource and a forbidden action; every such Deny audited on the caller's chain, identically in both cases; refines the tenant-mismatch `403` in [ADR-001 §F](ADR-001-platform.md) and [ADR-006 §C](ADR-006-api-contract.md) | Accepted | 2026-11-23 |

## Template

New ADRs start from [ADR-template.md](ADR-template.md). Number sequentially; once a number is assigned to a draft, it does not get reused even if the draft is abandoned (use `Status: Withdrawn` instead).

## Why ADRs

Architectural decisions accumulate context that is hard to recover later: what alternatives were considered, what constraints applied at the time, what trade-offs were accepted. Reading the current code shows *what* the project is; reading the ADRs shows *why*. We want contributors who arrive in 2027 or 2031 to understand the project from its ADRs, not have to reverse-engineer intent from commit history.

## Adding an ADR

1. Copy [ADR-template.md](ADR-template.md) → `ADR-NNN-short-title.md` (next sequential number)
2. Fill in Context, Decision, Consequences, Alternatives
3. Open a draft PR; mark "Ready for review" once complete
4. Discussion happens on the PR
5. Approval + 7-day cooling period during which any maintainer may object (per [GOVERNANCE.md](../../GOVERNANCE.md))
6. Merge with `Status: Accepted`
7. Update this index

## Status values

| Status | Meaning |
| --- | --- |
| Draft | In development; details may change |
| Proposed | PR open; under discussion |
| Accepted | Merged and in force |
| Superseded by ADR-XXX | Replaced; see linked ADR for current decision |
| Deprecated | No longer applicable but not formally replaced |
| Withdrawn | Number assigned but the proposal was abandoned |

`scripts/check-adr-immutable.sh` enforces these locally (via `scripts/check-all.sh`) and in CI. Every ADR's status must be one of the values above. Draft and Proposed ADRs may change freely, including to Withdrawn. An Accepted ADR may change only in its Status row, and only to `Deprecated` or to `Superseded by [ADR-NNN](ADR-NNN-title.md)`, naming another ADR that exists. Following "Superseded by" from any ADR must end at one that is Draft, Proposed, Accepted or Deprecated, so a replacement can itself be superseded or deprecated but not withdrawn while an ADR points at it. Superseded, Deprecated and Withdrawn ADRs do not change. The Status column of the index above must match each ADR's Status row, and every ADR must have a row. The check flags likely mistakes; it does not replace reviewing an ADR change.
