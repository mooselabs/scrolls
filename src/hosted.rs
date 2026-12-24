//! Command execution over an opened knowledge store.
use crate::{
    cli::*,
    credential::CredentialVerifier,
    model::*,
    policy, query,
    review::{
        OperationContext, dry_run_result, receipt_changes, validate_merged_review, wrap, wrap_at,
    },
    store::{Change, ChangeSet, KnowledgeStore, ProposalWrite, graph, one},
    work_ref::Adapter,
};
use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::IsTerminal,
};

mod inputs;

pub(crate) use inputs::{Inputs, actor, authorization_record, authorize, read_inputs};

type Audit<'a> = dyn Fn(&str, &[String]) -> Result<()> + 'a;

pub(crate) fn run(
    cli: &Cli,
    store: &dyn KnowledgeStore,
    work: &dyn Adapter,
    tenant: &TenantId,
    verifier: Option<&dyn CredentialVerifier>,
    credential: Option<&[u8]>,
) -> Result<Value> {
    reject_removed(cli)?;
    let unsupported = match cli.command {
        Cmd::Init { .. } => Some("init"),
        Cmd::Migrate => Some("migrate"),
        Cmd::Backup { .. } => Some("backup"),
        Cmd::Recover { .. } => Some("recover"),
        Cmd::Beads { .. } => Some("beads"),
        Cmd::Import { .. } => Some("import"),
        Cmd::Render { .. } => Some("render"),
        Cmd::VerifyExport { .. } => Some("verify-export"),
        Cmd::Serve { .. } => Some("serve"),
        Cmd::Doctor => Some("doctor"),
        Cmd::Consumed { .. } => Some("consumed"),
        _ => None,
    };
    if let Some(command) = unsupported {
        bail!("hosted store does not support {command}");
    }
    ensure!(
        cli.connection.is_none(),
        "hosted store does not support --connection"
    );
    let body = match &cli.command {
        Cmd::New(n) => Some(&n.body),
        Cmd::Edit { body, .. } => Some(body),
        _ => None,
    };
    if let Some(body) = body {
        let implicit_editor = matches!(cli.command, Cmd::Edit { .. })
            && body.body.is_none()
            && body.body_file.as_ref().is_none_or(|p| p.as_os_str() == "-")
            && std::io::stdin().is_terminal();
        ensure!(
            !body.editor && !implicit_editor,
            "hosted store does not support opening an editor"
        );
    }
    tenant.check_served_by(store.tenant())?;
    let (authorization, op) = authorize(cli, tenant, verifier, credential)?;
    check_label_move(cli)?;
    if cli.command.mutation() {
        actor(cli)?;
    }
    let mut prepared = None;
    let role = if authorization.requires_verification() {
        let branch = cli.proposal.as_deref().unwrap_or("main");
        let snapshot = authorization_record(cli)
            .map(|_| graph(store, tenant, Some(&store.head(branch)?)))
            .transpose()?;
        let mut args = read_inputs(cli, snapshot.as_ref(), None, None)?;
        args.bind_record(cli, snapshot.as_ref())?;
        let role = args.verify(cli, &authorization, &op)?;
        prepared = Some(args);
        role
    } else {
        cli.role
    };

    let branch = select_branch(cli, store)?;
    let before = graph(store, tenant, None)?;
    let metadata = ReadMetadata::load(store)?;
    let args = match prepared {
        Some(args) => args,
        None => read_inputs(cli, Some(&before), None, None)?,
    };
    let context = args.context(cli, tenant, &op, role, &before)?;
    Command {
        cli,
        store,
        work,
        mode: Mode::Hosted,
        branch,
        resolve_work: &|reference| {
            work.canonicalize(reference)
                .or_else(|| work.resolve_local(reference))
                .context("unknown work reference")?
        },
        audit: None,
    }
    .run(&before, &context, args, metadata)
}

pub(crate) fn check_label_move(cli: &Cli) -> Result<()> {
    if cli.command.moves_label() {
        ensure!(
            cli.role != Role::Agent,
            "label moves require --role human or a verified controller"
        );
        ensure!(
            cli.proposal.is_none(),
            "label moves operate on main; omit --proposal"
        );
    }
    Ok(())
}
pub(crate) fn reject_removed(cli: &Cli) -> Result<()> {
    if matches!(
        cli.command,
        Cmd::Ask { .. }
            | Cmd::Answer { .. }
            | Cmd::Accept { .. }
            | Cmd::Supersede { .. }
            | Cmd::Inbox { .. }
            | Cmd::Doctrine { .. }
            | Cmd::Stale
    ) {
        bail!(
            "document-specific commands were removed in 0.2.0; use new/status/link with batch for coupled changes, or query --file; see docs/migration-0.2.md"
        );
    }
    Ok(())
}
pub(crate) fn select_branch<'a>(cli: &'a Cli, store: &dyn KnowledgeStore) -> Result<&'a str> {
    let branch = cli.proposal.as_deref().unwrap_or("main");
    if cli.proposal.is_some() {
        proposal_name(store, branch)?;
    }
    store.select_branch(branch)?;
    Ok(branch)
}
fn proposal_name(s: &dyn KnowledgeStore, input: &str) -> Result<String> {
    if s.branches()?.contains(&input.to_string()) && input.starts_with("proposal/") {
        Ok(input.into())
    } else {
        bail!("unknown proposal {input}; use proposals")
    }
}
pub(crate) struct ReadMetadata {
    pub(crate) import: Option<ImportInfo>,
    routing: Value,
}

impl ReadMetadata {
    pub(crate) fn load(store: &dyn KnowledgeStore) -> Result<Self> {
        Ok(Self {
            import: one(store, "metadata", "import", None)?,
            routing: one(store, "metadata", "routing", None)?.unwrap_or(json!({})),
        })
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Mode {
    Hosted,
    Local,
    Shared,
}

pub(crate) struct Command<'a> {
    pub(crate) cli: &'a Cli,
    pub(crate) store: &'a dyn KnowledgeStore,
    pub(crate) work: &'a dyn Adapter,
    pub(crate) mode: Mode,
    pub(crate) branch: &'a str,
    pub(crate) resolve_work: &'a dyn Fn(&str) -> Result<String>,
    pub(crate) audit: Option<&'a Audit<'a>>,
}

impl Command<'_> {
    pub(crate) fn run(
        &self,
        before: &Graph,
        context: &OperationContext,
        inputs: Inputs,
        metadata: ReadMetadata,
    ) -> Result<Value> {
        let Self {
            cli, store, branch, ..
        } = *self;
        if let Some(replay) = self.replay(before, context, &inputs)? {
            return Ok(replay);
        }
        if let Cmd::Label {
            command:
                LabelCommand::Move {
                    id,
                    name,
                    to,
                    expect,
                    expect_absent,
                },
        } = &cli.command
        {
            ensure!(
                expect.is_some() != *expect_absent,
                "label moves require exactly one of --expect or --expect-absent"
            );
            let id = match &inputs.resolved_record {
                Some(record) => record.clone(),
                None => before.resolve(id)?,
            };
            let data = crate::label::move_to(store, &id, name, to, expect.as_deref(), context)?;
            return wrap(store, data, branch);
        }
        if matches!(cli.command, Cmd::Review { .. }) {
            return self.review(before, context);
        }
        if cli.command.mutation() {
            return self.mutate(before, context, inputs);
        }
        self.read(before, &metadata)
    }

    fn receipt_response(&self, result: Value, branch: &str) -> Result<Value> {
        if self.mode == Mode::Local {
            wrap(self.store, result, branch)
        } else {
            self.store.receipt_response(result, branch)
        }
    }

    pub(crate) fn replay(
        &self,
        before: &Graph,
        context: &OperationContext,
        inputs: &Inputs,
    ) -> Result<Option<Value>> {
        let Self {
            cli, store, branch, ..
        } = *self;
        if cli.command.mutation() {
            if let Some(result) = store.receipt(&context.op_id, &inputs.hash)? {
                if let Some(record) = inputs
                    .resolved_record
                    .as_ref()
                    .filter(|_| cli.command.moves_label())
                {
                    ensure!(
                        result["id"] == *record,
                        "operation receipt is for a different label record"
                    );
                }
                return self.receipt_response(result, branch).map(Some);
            }
            if self.mode == Mode::Shared && !cli.dry_run {
                if let Some(result) = store.resume(context, before, &context.op_id, &inputs.hash)? {
                    return self.receipt_response(result, branch).map(Some);
                }
            }
        }
        Ok(None)
    }

    fn mutate(&self, before: &Graph, context: &OperationContext, inputs: Inputs) -> Result<Value> {
        let Self {
            cli,
            store,
            branch,
            work,
            ..
        } = *self;
        let Inputs {
            body_value,
            file_content,
            ..
        } = inputs;
        let who = actor(cli)?;
        let op = &context.op_id;
        let mut graph = before.clone();
        use crate::mutation::Mutation;
        let mut ops = match &cli.command {
            Cmd::Batch { .. } => crate::mutation::parse(file_content.as_deref().unwrap())?,
            Cmd::New(n) => {
                let mut fields = crate::mutation::fields(&n.field)?;
                // Envelope metadata is applied after creation, before validation below.
                let mut r = graph.schema.new_record(
                    &n.kind,
                    &n.title,
                    body_value.as_deref().unwrap(),
                    who,
                )?;
                if let Some(v) = &n.confidence {
                    r.confidence = v.clone();
                }
                if let Some(v) = n.review_every {
                    r.review_every = v;
                }
                for (k, v) in std::mem::take(&mut fields) {
                    r.fields[&k] = v;
                }
                r.owner = n.owner.clone().unwrap_or_else(|| who.into());
                graph.records.insert(r.id.clone(), r.clone());
                vec![]
            }
            Cmd::Edit {
                id,
                expect,
                title,
                owner,
                field,
                confidence,
                review_every,
                last_reviewed,
                ..
            } => vec![Mutation::Edit {
                id: id.clone(),
                expect: Some(*expect),
                title: title.clone(),
                body: body_value,
                owner: owner.clone(),
                fields: crate::mutation::fields(field)?,
                confidence: confidence.clone(),
                review_every: *review_every,
                last_reviewed: last_reviewed.clone(),
            }],
            Cmd::Status { id, state, expect } => vec![Mutation::Status {
                id: id.clone(),
                state: state.clone(),
                expect: Some(*expect),
            }],
            Cmd::Link {
                from,
                rel,
                to,
                why,
                expect,
                expect_to,
            } => vec![Mutation::Link {
                from: from.clone(),
                rel: rel.clone(),
                to: to.clone(),
                why: why.clone(),
                expect: Some(*expect),
                expect_to: *expect_to,
            }],
            Cmd::Unlink {
                from,
                rel,
                to,
                expect,
                expect_to,
            } => vec![Mutation::Unlink {
                from: from.clone(),
                rel: rel.clone(),
                to: to.clone(),
                expect: Some(*expect),
                expect_to: *expect_to,
            }],
            _ => vec![],
        };
        let mut affected = BTreeSet::new();
        let mut result = json!({});
        if !ops.is_empty() {
            (graph, affected, result) = crate::mutation::apply(before, &ops, who, work)?;
            for op in &mut ops {
                if let Mutation::Status { id, .. } = op {
                    if let Some(h) = id.strip_prefix('$') {
                        *id = result["handles"][h]
                            .as_str()
                            .context("missing batch handle")?
                            .into();
                    }
                }
            }
        } else if matches!(cli.command, Cmd::New(_)) {
            affected = graph
                .records
                .keys()
                .filter(|id| !before.records.contains_key(*id))
                .cloned()
                .collect();
            result = json!({"id":affected.first()});
        }
        let config_change = if let Cmd::Schema {
            command: SchemaCommand::Apply { expect, .. },
        } = &cli.command
        {
            ensure_schema_revision(&before.schema, expect)?;
            let mut configured = crate::schema::Schema::parse(file_content.as_deref().unwrap())?;
            configured.resolve_pins(&graph)?;
            graph.schema = configured;
            result = json!({"schema_revision":graph.schema.revision(),"schema":graph.schema});
            true
        } else {
            false
        };
        if matches!(cli.command, Cmd::New(_)) {
            for id in &affected {
                policy::extract_links(&mut graph, id, who, work);
            }
        }
        policy::validate_change(before, &graph, &BTreeSet::new(), work)?;
        let guarded = crate::mutation::guards(
            &before.schema,
            before,
            &graph,
            &ops,
            who,
            context.role.name(),
        )
        .is_err();
        let protected = config_change
            || affected.iter().any(|id| {
                graph
                    .schema
                    .protected(&graph.records[id], context.role.name())
            })
            || (guarded && context.role == Role::Agent);
        if !protected && cli.proposal.is_none() {
            crate::mutation::guards(
                &before.schema,
                before,
                &graph,
                &ops,
                who,
                context.role.name(),
            )?;
        }
        let mut target = branch.to_string();
        let mut proposal = None;
        if cli.proposal.is_some() {
            let p = store
                .proposals()?
                .into_iter()
                .find(|p| p.branch == branch)
                .context("missing proposal metadata")?;
            if p.status != "pending" {
                bail!("proposal is {}; cannot append writes", p.status)
            }
        } else if protected {
            target = format!("proposal/{}", uuid::Uuid::new_v4().simple());
            proposal = Some(Proposal {
                branch: target.clone(),
                base: store.revision()?,
                actor: who.into(),
                status: "pending".into(),
                reason: None,
            });
        }
        if target == "main" {
            let allocated = store.allocate_aliases(before, &mut graph)?;
            result = crate::store::alias_result(result, &allocated);
            policy::validate_change(before, &graph, &BTreeSet::new(), work)?;
        }
        result["branch"] = json!(target);
        result["op_id"] = json!(op);
        result["records"] = json!(
            affected
                .iter()
                .map(|id| (&graph.records[id].id, graph.records[id].revision))
                .collect::<std::collections::BTreeMap<_, _>>()
        );
        if cli.dry_run {
            return wrap(store, dry_run_result(result), branch);
        }
        let mut changes = ChangeSet::graph(before, &graph)?;
        if config_change {
            changes.push(Change::put("metadata", "ontology", &graph.schema)?);
        }
        let requirements = crate::mutation::requirements(before, &graph, &ops)?;
        if !requirements.is_empty() {
            changes.push(Change::put(
                "metadata",
                &format!("guard:{}", digest(op)),
                &requirements,
            )?);
        }

        if let Some(p) = &proposal {
            changes.push(Change::put("metadata", &target, p)?);
        }
        changes.extend(receipt_changes(context, &result)?);
        let message = format!("{} by {who}", serde_json::to_string(&cli.command)?);
        if let Some(p) = &proposal {
            let result = store.propose(
                context,
                ProposalWrite {
                    changes: &changes,
                    message: &message,
                    target: &target,
                    start: None,
                    proposal: p,
                    result: &result,
                },
            )?;
            return self.receipt_response(result, &target);
        }
        store.commit(&changes, &message, who)?;
        wrap(store, result, &target)
    }

    fn read(&self, graph: &Graph, metadata: &ReadMetadata) -> Result<Value> {
        let Self {
            cli,
            store,
            branch,
            work,
            ..
        } = *self;
        let who = cli.actor.as_deref().unwrap_or("reader");
        let revision = store.revision()?;
        let mut consumed = vec![];
        let store_id: Option<String> = one(store, "metadata", "store_id", None)?;
        let reads = crate::read::View {
            graph,
            routing: &metadata.routing,
            work,
            store_id: store_id.as_deref(),
            actor: who,
        };
        let labelled = match &cli.command {
            Cmd::Show {
                id,
                label: Some(name),
                ..
            } => Some(reads.at_label(store, &revision, id, name)?),
            _ => None,
        };
        let (revision, graph) = labelled
            .as_ref()
            .map_or((revision.as_str(), graph), |target| {
                (target.revision.as_str(), &target.graph)
            });
        let reads = crate::read::View { graph, ..reads };
        let data = match &cli.command {
            Cmd::List { filters } => {
                let rows = reads.execute(crate::read::Operation::Records {
                    filters,
                    terms: None,
                    limit: usize::MAX,
                })?;
                if self.mode != Mode::Local {
                    consumed = rows
                        .as_array()
                        .unwrap()
                        .iter()
                        .filter_map(|r| r["id"].as_str().map(str::to_owned))
                        .collect();
                }
                rows
            }
            Cmd::Schema { command } => match command {
                SchemaCommand::Show => reads.execute(crate::read::Operation::Schema)?,
                SchemaCommand::Export => json!({"yaml":serde_yaml::to_string(&graph.schema)?}),
                SchemaCommand::Validate { file } => {
                    let mut configured = crate::schema::Schema::parse(&fs::read_to_string(file)?)?;
                    configured.resolve_pins(graph)?;
                    let mut after = graph.clone();
                    after.schema = configured;
                    policy::validate_change(graph, &after, &BTreeSet::new(), work)?;
                    json!({"valid":true,"schema_revision":after.schema.revision()})
                }
                SchemaCommand::Apply { .. } => unreachable!(),
            },
            Cmd::Query { file, path, at } => {
                let expression: query::Expr = serde_yaml::from_str(&fs::read_to_string(file)?)?;
                reads.execute(crate::read::Operation::Query {
                    expression: &expression,
                    actor: who,
                    paths: path,
                    at: at.as_deref(),
                })?
            }
            Cmd::Show {
                id,
                provenance,
                label,
            } => {
                let id = match &labelled {
                    Some(target) => target.id.clone(),
                    None => reads.resolve(id)?,
                };
                let mut data = reads.execute(crate::read::Operation::Document {
                    id: &id,
                    provenance: *provenance,
                })?;
                consumed.push(id);
                if let Some(name) = label {
                    data["label"] = json!(name);
                    data["resolved_revision"] = json!(revision);
                }
                data
            }
            Cmd::Label {
                command: LabelCommand::List { id },
            } => {
                let id = reads.resolve(id)?;
                json!({"id":id,"labels":crate::label::list(store, &id, revision)?})
            }
            Cmd::Search {
                terms,
                limit,
                filters,
            } => {
                let rows = reads.execute(crate::read::Operation::Records {
                    filters,
                    terms: Some(terms),
                    limit: *limit,
                })?;
                consumed = rows
                    .as_array()
                    .unwrap()
                    .iter()
                    .filter_map(|r| r["id"].as_str().map(str::to_owned))
                    .collect();
                rows
            }
            Cmd::Walk {
                id,
                rel,
                depth,
                direction,
                full,
            } => reads.execute(crate::read::Operation::Walk {
                id,
                rel: rel.as_deref(),
                depth: *depth,
                direction: *direction,
                full: *full,
            })?,
            Cmd::Context { id, bead, budget } => {
                let packet = if let Some(reference) = bead {
                    let reference = (self.resolve_work)(reference)?;
                    query::bead_packet(graph, &reference, work, *budget)?
                } else {
                    reads.execute(crate::read::Operation::Context {
                        id: id.as_deref().context("missing context ID")?,
                        budget: *budget,
                    })?
                };
                consumed = packet["items"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .filter_map(|v| v["id"].as_str().map(str::to_string))
                    .collect();
                packet
            }
            Cmd::Prime { budget } => {
                let packet = reads.execute(crate::read::Operation::Prime { budget: *budget })?;
                consumed = graph.schema.pins.clone();
                packet
            }
            Cmd::Proposals => json!(crate::read::proposals(store)?),
            Cmd::History { id } => {
                let id = id.as_deref().map(|id| graph.resolve(id)).transpose()?;
                json!(crate::read::history(store, revision, id.as_deref())?)
            }
            Cmd::Lint => {
                let mut lint = policy::lint(graph, work);
                lint.extend(policy::lint_routing(&metadata.routing));
                let original_debt = metadata
                    .import
                    .as_ref()
                    .map(|i| i.lint_debt.clone())
                    .unwrap_or_default();
                let debt = one::<BTreeSet<String>>(store, "metadata", "validation_debt", None)?
                    .unwrap_or(original_debt);
                json!({"errors":lint.difference(&debt).collect::<Vec<_>>(),"historical_debt":lint.intersection(&debt).collect::<Vec<_>>(),"warnings":[]})
            }
            _ => bail!("unsupported command"),
        };
        if self.mode != Mode::Local
            && matches!(
                cli.command,
                Cmd::Walk { .. } | Cmd::Query { .. } | Cmd::Lint
            )
        {
            // These operations evaluate the complete graph. Report that conservative
            // input set rather than claiming an empty consumption set.
            consumed = graph.records.keys().cloned().collect();
        }
        if let Some(audit) = self.audit.filter(|_| !consumed.is_empty()) {
            audit(revision, &consumed)?;
        }
        let mut response = wrap_at(data, branch, revision);
        if self.mode != Mode::Local {
            add_consumption(store, &mut response, revision, graph, consumed)?;
        }
        Ok(response)
    }

    fn review(
        &self,
        main_graph: &Graph,
        context: &crate::review::OperationContext,
    ) -> Result<Value> {
        let cli = self.cli;
        let s = self.store;
        let op = &context.op_id;
        let Cmd::Review {
            action,
            branch: arg,
            reason,
            review_token,
        } = &cli.command
        else {
            unreachable!()
        };
        let action = action.as_str();
        let arg = arg.as_deref();
        let reason = reason.as_deref();
        if action != "accept" && review_token.is_some() {
            bail!(
                "--review-token is only valid for review accept; omit it for inspection or rejection"
            )
        }
        let deciding = action == "accept" || action == "reject";
        let name = proposal_name(
            s,
            if deciding {
                arg.context("review accept|reject requires a proposal branch")?
            } else {
                if arg.is_some() {
                    bail!("review BRANCH takes one positional argument")
                }
                action
            },
        )?;
        let mut proposal = s
            .proposals()?
            .into_iter()
            .find(|p| p.branch == name)
            .context("proposal metadata missing")?;
        if !deciding {
            let mut data = crate::read::proposal_detail(s, &name)?;
            if proposal.status == "pending" {
                let reviewed_main = graph(
                    s,
                    &context.tenant,
                    Some(data["main_revision"].as_str().context("main revision")?),
                )?;
                let old = graph(
                    s,
                    &context.tenant,
                    Some(data["base_revision"].as_str().context("base revision")?),
                )?;
                let proposed = graph(
                    s,
                    &context.tenant,
                    Some(
                        data["proposal_revision"]
                            .as_str()
                            .context("proposal revision")?,
                    ),
                )?;
                let mut candidate = ChangeSet::graph(&old, &proposed)?.candidate(&reviewed_main)?;
                candidate.import_members.extend(proposed.import_members);
                if proposed.schema != old.schema {
                    candidate.schema = proposed.schema;
                }
                let allocated = s.allocate_aliases(&reviewed_main, &mut candidate)?;
                data = crate::store::alias_result(data, &allocated);
            }
            let mut response = wrap(s, data.clone(), &name)?;
            response["revision"] = data["proposal_revision"].clone();
            if self.mode == Mode::Hosted {
                let revision = data["proposal_revision"]
                    .as_str()
                    .context("proposal revision")?;
                let proposed = graph(s, &context.tenant, Some(revision))?;
                add_consumption(
                    s,
                    &mut response,
                    revision,
                    &proposed,
                    proposed.records.keys().cloned(),
                )?;
            }
            return Ok(response);
        }
        if cli.proposal.is_some() {
            bail!("review decisions run from main; omit --proposal")
        }
        if context.role != Role::Human {
            bail!("proposal review decisions require --role human; agent actors cannot accept")
        }
        if proposal.status != "pending" {
            bail!("proposal is already {}", proposal.status)
        }
        let who = actor(cli)?;
        if action == "reject" {
            let reason = reason
                .filter(|r| !r.trim().is_empty())
                .context("review reject requires --reason")?;
            proposal.status = "rejected".into();
            proposal.reason = Some(reason.into());
            let result = json!({"proposal":proposal,"op_id":op});
            let result = s.reject(context, &proposal, &result)?;
            return if !cli.dry_run {
                self.receipt_response(result, &name)
            } else {
                wrap(s, result, &name)
            };
        }
        let base = s.head("main")?;
        let proposal_revision = s.head(&name)?;
        let token = review_token.as_deref().with_context(|| {
            format!(
                "review accept requires --review-token; run scrolls review {name} and pass its token"
            )
        })?;
        crate::review_token::ReviewToken::require_current(
            token,
            &proposal.branch,
            &base,
            &proposal_revision,
        )?;
        let result = s.accept(
            context,
            main_graph,
            &proposal,
            (&base, &proposal_revision),
            &mut || validate_merged_review(s, main_graph, (who, context.role), self.work),
        )?;
        wrap(s, result, "main")
    }
}

fn add_consumption(
    store: &dyn KnowledgeStore,
    response: &mut Value,
    revision: &str,
    graph: &Graph,
    records: impl IntoIterator<Item = String>,
) -> Result<()> {
    let store_id: Option<String> = one(store, "metadata", "store_id", None)?;
    response["consumed"] = json!({
        "store_id": store_id,
        "revision": revision,
        "schema_revision": graph.schema.revision(),
        "records": records.into_iter().map(|id| {
            let revision = graph.records[&id].revision;
            (id, revision)
        }).collect::<BTreeMap<_, _>>(),
    });
    Ok(())
}
fn ensure_schema_revision(schema: &crate::schema::Schema, expect: &str) -> Result<()> {
    if schema.revision() != expect {
        bail!("stale schema revision; run schema show and retry with a fresh --op-id");
    }
    Ok(())
}
