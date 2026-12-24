//! Engine review validation and operation input, independent of CLI parsing.
use crate::{
    model::{Graph, Proposal, Role, TenantId, now},
    policy,
    store::{self, AliasAllocations, Change, ChangeSet, KnowledgeStore},
};
use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use std::collections::BTreeSet;

pub struct OperationContext {
    pub tenant: TenantId,
    pub op_id: String,
    pub args_hash: String,
    // Recovery distinguishes caller-supplied IDs from resolved IDs.
    pub explicit_op_id: bool,
    pub actor: Option<String>,
    pub role: Role,
    pub dry_run: bool,
    // Persist the original command JSON, never the normalized fingerprint.
    pub command: Value,
    pub review: Option<ReviewRequest>,
    pub recovery: Option<RecoveryRequest>,
}

impl OperationContext {
    /// Refuse a request for another tenant before accessing any store data.
    pub fn check_tenant(&self, store: &dyn KnowledgeStore) -> Result<()> {
        self.tenant.check_served_by(store.tenant())
    }
}

pub struct ReviewRequest {
    pub action: String,
    pub token: Option<String>,
    pub reason: Option<String>,
}

pub struct RecoveryRequest {
    pub operation: String,
    pub abandon: bool,
    pub resume: bool,
    pub reason: Option<String>,
}

// BKLG-20261108-enit: storage's shared review protocol still uses the String API.
pub(crate) fn receipt(context: &OperationContext, result: &Value) -> Result<String> {
    Ok(receipt_changes(context, result)?.to_sql())
}

pub(crate) fn receipt_payload(
    op_id: &str,
    args_hash: &str,
    actor: &str,
    role: Role,
    result: &Value,
) -> Value {
    json!({
        "op_id": op_id,
        "args_hash": args_hash,
        "actor": actor,
        "role": role,
        "result": result,
        "committed_at": now(),
    })
}

/// Build the operation receipt rows to commit atomically with a write.
pub fn receipt_changes(context: &OperationContext, result: &Value) -> Result<ChangeSet> {
    let actor = context
        .actor
        .as_deref()
        .context("operation receipt requires an actor")?;
    let mut payload = receipt_payload(
        &context.op_id,
        &context.args_hash,
        actor,
        context.role,
        result,
    );
    payload["command"] = context.command.clone();
    Ok(ChangeSet::from(Change::put(
        "operations",
        &context.op_id,
        &payload,
    )?))
}
/// Wrap a proposed operation result for a dry run.
pub fn dry_run_result(result: Value) -> Value {
    json!({"dry_run":true,"result":result})
}

/// Read an operation receipt and refuse reuse of its ID with a different fingerprint.
pub fn receipt_result(payload: &str, op_id: &str, args_hash: &str) -> Result<Value> {
    let receipt: Value = serde_json::from_str(payload)?;
    anyhow::ensure!(
        receipt["args_hash"] == args_hash,
        "--op-id {op_id} was already used with different arguments or attribution"
    );
    Ok(receipt["result"].clone())
}

/// Build the result of a validated acceptance, including the original token.
pub fn acceptance_result(
    context: &OperationContext,
    proposal: &Proposal,
    (base, proposal_revision): (&str, &str),
    allocated: &AliasAllocations,
) -> Result<Value> {
    let token = context
        .review
        .as_ref()
        .context("not a review decision")?
        .token
        .as_deref()
        .context("review acceptance requires its original token")?;
    if context.dry_run {
        return Ok(json!({
            "dry_run":true,"validated":true,"proposal":proposal.branch,"base":base,
            "validated_base":base,"proposal_revision":proposal_revision,"review_token":token,
        }));
    }
    Ok(store::alias_result(
        json!({
            "proposal":proposal,"op_id":context.op_id,"validated_base":base,
            "proposal_revision":proposal_revision,"review_token":token,
        }),
        allocated,
    ))
}

pub(crate) fn wrap(store: &dyn KnowledgeStore, data: Value, branch: &str) -> Result<Value> {
    Ok(wrap_at(data, branch, &store.revision()?))
}

pub(crate) fn wrap_at(data: Value, branch: &str, revision: &str) -> Value {
    json!({"schema_version":2,"ok":true,"revision":revision,"branch":branch,"data":data})
}
pub(crate) fn validate_review_candidate(
    main_graph: &Graph,
    merged: &Graph,
    requirements: &[crate::mutation::Requirement],
    routing: &Value,
    authority: (&str, Role),
    work: &dyn crate::work_ref::Adapter,
) -> Result<()> {
    let (who, role) = authority;
    for (id, source) in &merged.import_sources {
        if !main_graph.import_sources.contains_key(id)
            && (source.schema_hash != main_graph.schema.revision()
                || source.schema_hash != merged.schema.revision())
        {
            bail!("stale_plan: import schema changed; reject proposal and create a new plan");
        }
    }
    policy::validate_change(main_graph, merged, &Default::default(), work)?;
    main_graph
        .schema
        .guards(main_graph, merged, who, role.name())?;
    merged.schema.guards(main_graph, merged, who, role.name())?;
    for req in requirements {
        req.check(who, role.name())?;
    }
    let errors = policy::lint_routing(routing);
    if !errors.is_empty() {
        bail!(
            "invalid routing triggers: {}",
            errors.into_iter().collect::<Vec<_>>().join("; ")
        );
    }
    Ok(())
}

/// Validate the backend's uncommitted merged view before publishing it.
pub(crate) fn validate_merged_review(
    store: &dyn KnowledgeStore,
    main: &Graph,
    authority: (&str, Role),
    work: &dyn crate::work_ref::Adapter,
) -> Result<()> {
    let merged = store::graph(store, store.tenant(), None)?;
    crate::markdown_import::health(store, &merged, None)?;
    crate::source_import::health(&merged, &store::import_files(store, None)?)?;

    let main_guards = store
        .rows("metadata", Some("main"))?
        .into_iter()
        .filter_map(|(key, _)| key.starts_with("guard:").then_some(key))
        .collect::<BTreeSet<_>>();
    let mut requirements = vec![];
    for (key, payload) in store.rows("metadata", None)? {
        if key.starts_with("guard:") && !main_guards.contains(&key) {
            requirements.extend(serde_json::from_str::<Vec<crate::mutation::Requirement>>(
                &payload,
            )?);
        }
    }
    let routing = store::one(store, "metadata", "routing", None)?.unwrap_or(json!({}));
    validate_review_candidate(main, &merged, &requirements, &routing, authority, work)
}
