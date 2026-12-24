use anyhow::{Context, Result, bail, ensure};
use clap::Parser;
use scrolls::{
    app::run_on_store,
    cli::Cli,
    credential::{CredentialRefusal, CredentialVerifier, VerificationRequest},
    model::{Graph, Proposal, Role, TenantId, now},
    mutation::Requirement,
    policy,
    schema::{AliasSequence, Schema},
    store::{
        self, Change, ChangeSet, HistoryEntry, KnowledgeStore, LogEntry, OperationContext,
        ProposalWrite, RowChange, acceptance_result, dry_run_result, receipt_changes,
        receipt_result,
    },
    work_ref::Adapter,
};
use serde_json::{Value, json};
use std::{
    cell::RefCell,
    collections::{BTreeMap, BTreeSet},
    fs,
};

const ONTOLOGY: &str = "
format: 2
kinds:
  page:
    initial: draft
    states: [draft, current]
    transitions: {draft: [current]}
    write: {agent: direct, human: direct}
relations:
  cites: {from: [page], to: [page], affects: source}
  tracked_by: {from: [page], to: [], external: [work], affects: source}
";

struct Work;

impl Adapter for Work {
    fn canonicalize(&self, reference: &str) -> Option<Result<String>> {
        reference
            .starts_with("work://example/")
            .then(|| Ok(reference.into()))
    }

    fn resolve_local(&self, input: &str) -> Option<Result<String>> {
        input
            .strip_prefix("ticket:")
            .map(|id| Ok(format!("work://example/{id}")))
    }

    fn summary(&self, reference: &str) -> Value {
        json!({"reference": reference, "title": "Hosted work item"})
    }
}

type Rows = BTreeMap<String, String>;
type Tables = BTreeMap<String, Rows>;

fn apply(rows: &mut Tables, changes: &ChangeSet) -> Result<()> {
    for change in &changes.changes {
        match change {
            Change::Put { table, id, payload } | Change::Insert { table, id, payload } => {
                let entries = rows.entry(table.clone()).or_default();
                if matches!(change, Change::Insert { .. }) {
                    ensure!(!entries.contains_key(id), "row already exists");
                }
                entries.insert(id.clone(), payload.clone());
            }
            Change::DeleteEdge { id } => {
                rows.entry("edges".into()).or_default().remove(id);
            }
        }
    }
    Ok(())
}

struct Snapshot {
    parent: Option<String>,
    tables: Tables,
    log: LogEntry,
}

struct State {
    selected: String,
    heads: BTreeMap<String, String>,
    snapshots: BTreeMap<String, Snapshot>,
    proposals: BTreeMap<String, ChangeSet>,
}

struct Memory {
    tenant: TenantId,
    work: Work,
    state: RefCell<State>,
    working: RefCell<Option<Tables>>,
}

impl Memory {
    fn new() -> Result<Self> {
        let root = "memory-0".to_owned();
        let initial = Snapshot {
            parent: None,
            tables: Tables::new(),
            log: LogEntry {
                store_revision: root.clone(),
                actor: "system".into(),
                time: now(),
                message: "Created".into(),
            },
        };
        let memory = Self {
            tenant: "hosted-test".parse()?,
            work: Work,
            state: RefCell::new(State {
                selected: "main".into(),
                heads: BTreeMap::from([("main".into(), root.clone())]),
                snapshots: BTreeMap::from([(root, initial)]),
                proposals: BTreeMap::new(),
            }),
            working: RefCell::new(None),
        };
        let changes = ChangeSet {
            changes: vec![
                Change::put("metadata", "schema", &4)?,
                Change::put("metadata", "store_id", &"in-memory")?,
                Change::put("metadata", "ontology", &Schema::parse(ONTOLOGY)?)?,
            ],
        };
        memory.bootstrap(&changes, "Bootstrap", "system", &mut || Ok(()))?;
        Ok(memory)
    }

    fn publish(
        &self,
        branch: &str,
        base: &str,
        tables: Tables,
        message: &str,
        actor: &str,
    ) -> String {
        let mut state = self.state.borrow_mut();
        let revision = format!("memory-{}", state.snapshots.len());
        state.snapshots.insert(
            revision.clone(),
            Snapshot {
                parent: Some(base.into()),
                tables,
                log: LogEntry {
                    store_revision: revision.clone(),
                    actor: actor.into(),
                    time: now(),
                    message: message.into(),
                },
            },
        );
        state.heads.insert(branch.into(), revision.clone());
        state.selected = branch.into();
        revision
    }

    fn tables(&self, base: &str) -> Tables {
        self.state.borrow().snapshots[base].tables.clone()
    }

    fn graph(&self, at: Option<&str>) -> Result<Graph> {
        store::graph(self, &self.tenant, at)
    }

    fn validate(&self, base: &str, changes: &ChangeSet) -> Result<()> {
        if changes.changes_graph() {
            let before = self.graph(Some(base))?;
            policy::validate_change(
                &before,
                &changes.candidate(&before)?,
                &BTreeSet::new(),
                &self.work,
            )?;
        }
        Ok(())
    }

    fn validate_working(
        &self,
        tables: &Tables,
        validate: &mut dyn FnMut() -> Result<()>,
    ) -> Result<()> {
        assert!(self.working.replace(Some(tables.clone())).is_none());
        let checked = validate();
        self.working.replace(None);
        checked
    }

    fn lineage(&self, at: &str) -> Result<Vec<String>> {
        let mut revision = self.head(at)?;
        let state = self.state.borrow();
        let mut lineage = vec![revision.clone()];
        while let Some(parent) = &state.snapshots[&revision].parent {
            revision = parent.clone();
            lineage.push(revision.clone());
        }
        lineage.reverse();
        Ok(lineage)
    }

    fn cli(&self, args: &[&str]) -> Cli {
        Cli::try_parse_from(
            [
                "scrolls",
                "--store",
                "unused-store",
                "--dolt",
                "unused-dolt",
            ]
            .into_iter()
            .chain(args.iter().copied()),
        )
        .unwrap()
    }

    fn command(&self, args: &[&str]) -> Result<Value> {
        let mut cli = self.cli(args);
        // Tests use explicit attribution even when the environment sets SCROLLS_ACTOR.
        cli.actor = Some("tester".into());
        run_on_store(&cli, self, &self.work, &self.tenant, None, None)
    }
}

impl KnowledgeStore for Memory {
    fn tenant(&self) -> &TenantId {
        &self.tenant
    }

    fn select_branch(&self, branch: &str) -> Result<()> {
        let mut state = self.state.borrow_mut();
        ensure!(state.heads.contains_key(branch), "unknown branch {branch}");
        state.selected = branch.into();
        Ok(())
    }

    fn check_import_reservation(&self, _: &str, _: &str) -> Result<()> {
        bail!("import reservations are outside this fixture")
    }

    fn check_identity(&self, op: &str, hash: &str) -> Result<()> {
        self.receipt(op, hash)?;
        Ok(())
    }

    fn check_bootstrap_ready(&self) -> Result<()> {
        ensure!(
            self.graph(None)?.records.is_empty(),
            "store already populated"
        );
        Ok(())
    }

    fn encoded_request_size(&self, changes: &ChangeSet) -> usize {
        changes
            .changes
            .iter()
            .map(|change| match change {
                Change::Put { table, id, payload } | Change::Insert { table, id, payload } => {
                    table.len() + id.len() + payload.len()
                }
                Change::DeleteEdge { id } => id.len(),
            })
            .sum()
    }

    fn commit(&self, changes: &ChangeSet, message: &str, actor: &str) -> Result<()> {
        self.commit_checked(changes, message, actor, false, &mut || Ok(()))?;
        Ok(())
    }

    fn commit_checked(
        &self,
        changes: &ChangeSet,
        message: &str,
        actor: &str,
        _: bool,
        validate: &mut dyn FnMut() -> Result<()>,
    ) -> Result<String> {
        let branch = self.state.borrow().selected.clone();
        let base = self.head(&branch)?;
        self.validate(&base, changes)?;
        let mut tables = self.tables(&base);
        apply(&mut tables, changes)?;
        self.validate_working(&tables, validate)?;
        let revision = self.publish(&branch, &base, tables, message, actor);
        if let Some(pending) = self.state.borrow_mut().proposals.get_mut(&branch) {
            pending.extend(changes.clone());
        }
        Ok(revision)
    }

    fn bootstrap(
        &self,
        changes: &ChangeSet,
        message: &str,
        actor: &str,
        validate: &mut dyn FnMut() -> Result<()>,
    ) -> Result<String> {
        self.check_bootstrap_ready()?;
        let base = self.head("main")?;
        let before = self.graph(Some(&base))?;
        let mut tables = self.tables(&base);
        apply(&mut tables, changes)?;
        let debt = tables["metadata"]
            .get("validation_debt")
            .map(|row| serde_json::from_str(row))
            .transpose()?
            .unwrap_or_default();
        policy::validate_bootstrap(&before, &changes.candidate(&before)?, &debt, &self.work)?;
        self.validate_working(&tables, validate)?;
        Ok(self.publish("main", &base, tables, message, actor))
    }

    fn propose(&self, context: &OperationContext, write: ProposalWrite<'_>) -> Result<Value> {
        context.check_tenant(self)?;
        let base = self.head(write.start.unwrap_or(&write.proposal.base))?;
        self.validate(&base, write.changes)?;
        let mut tables = self.tables(&base);
        apply(&mut tables, write.changes)?;
        self.publish(
            write.target,
            &base,
            tables,
            write.message,
            context.actor.as_deref().context("actor")?,
        );
        self.state
            .borrow_mut()
            .proposals
            .insert(write.target.into(), write.changes.clone());
        Ok(write.result.clone())
    }

    fn reject(
        &self,
        context: &OperationContext,
        proposal: &Proposal,
        result: &Value,
    ) -> Result<Value> {
        context.check_tenant(self)?;
        if context.dry_run {
            return Ok(dry_run_result(result.clone()));
        }
        let base = self.head(&proposal.branch)?;
        let mut tables = self.tables(&base);
        let mut changes = ChangeSet::from(Change::put("metadata", &proposal.branch, proposal)?);
        changes.extend(receipt_changes(context, result)?);
        apply(&mut tables, &changes)?;
        self.publish(
            &proposal.branch,
            &base,
            tables,
            "Reject",
            context.actor.as_deref().context("actor")?,
        );
        self.state.borrow_mut().proposals.remove(&proposal.branch);
        Ok(result.clone())
    }

    fn accept(
        &self,
        context: &OperationContext,
        main: &Graph,
        proposal: &Proposal,
        (base, proposed): (&str, &str),
        validate: &mut dyn FnMut() -> Result<()>,
    ) -> Result<Value> {
        context.check_tenant(self)?;
        ensure!(
            self.head("main")? == base && self.head(&proposal.branch)? == proposed,
            "heads changed"
        );
        let mut changes = self.state.borrow().proposals[&proposal.branch].clone();
        let mut merged = self.tables(base);
        let original = self.tables(&proposal.base);
        for change in &changes.changes {
            let (table, key) = match change {
                Change::Put { table, id, .. } | Change::Insert { table, id, .. } => {
                    (table.as_str(), id)
                }
                Change::DeleteEdge { id } => ("edges", id),
            };
            ensure!(
                original.get(table).and_then(|rows| rows.get(key))
                    == merged.get(table).and_then(|rows| rows.get(key)),
                "proposal conflicts with main at {table}/{key}"
            );
        }
        let before_aliases = changes.candidate(main)?;
        let mut candidate = before_aliases.clone();
        let allocated = self.allocate_aliases(main, &mut candidate)?;
        changes.extend(ChangeSet::graph(&before_aliases, &candidate)?);
        policy::validate_change(main, &candidate, &BTreeSet::new(), &self.work)?;
        apply(&mut merged, &changes)?;
        self.validate_working(&merged, validate)?;
        let mut accepted = proposal.clone();
        accepted.status = "accepted".into();
        accepted.reason = context
            .review
            .as_ref()
            .and_then(|review| review.reason.clone());
        let result = acceptance_result(context, &accepted, (base, proposed), &allocated)?;
        if !context.dry_run {
            let mut publication =
                ChangeSet::from(Change::put("metadata", &proposal.branch, &accepted)?);
            publication.extend(receipt_changes(context, &result)?);
            apply(&mut merged, &publication)?;
            self.publish(
                "main",
                base,
                merged,
                "Accept",
                context.actor.as_deref().context("actor")?,
            );
            self.state.borrow_mut().proposals.remove(&proposal.branch);
        }
        Ok(result)
    }

    fn recover(&self, _: &OperationContext) -> Result<Value> {
        bail!("unexpected recovery")
    }

    fn resume(&self, _: &OperationContext, _: &Graph, _: &str, _: &str) -> Result<Option<Value>> {
        bail!("unexpected resume")
    }

    fn receipt(&self, op: &str, hash: &str) -> Result<Option<Value>> {
        let mut result = None;
        for branch in self.branches()? {
            if let Some(payload) = self.one("operations", op, Some(&branch))? {
                result = Some(receipt_result(&payload, op, hash)?);
            }
        }
        Ok(result)
    }

    fn head(&self, reference: &str) -> Result<String> {
        let state = self.state.borrow();
        if let Some(revision) = state.heads.get(reference) {
            return Ok(revision.clone());
        }
        ensure!(
            state.snapshots.contains_key(reference),
            "unknown revision {reference}"
        );
        Ok(reference.into())
    }

    fn revision(&self) -> Result<String> {
        self.head(&self.state.borrow().selected)
    }

    fn branches(&self) -> Result<Vec<String>> {
        Ok(self.state.borrow().heads.keys().cloned().collect())
    }

    fn base_revision(&self, main: &str, proposal: &str) -> Result<String> {
        let ours = self.lineage(main)?.into_iter().collect::<BTreeSet<_>>();
        self.lineage(proposal)?
            .into_iter()
            .rev()
            .find(|rev| ours.contains(rev))
            .context("no common revision")
    }

    fn rows(&self, table: &str, at: Option<&str>) -> Result<Vec<(String, String)>> {
        let working = self.working.borrow();
        if let (None, Some(tables)) = (at, working.as_ref()) {
            return Ok(tables
                .get(table)
                .cloned()
                .unwrap_or_default()
                .into_iter()
                .collect());
        }
        let base = match at {
            Some(reference) => self.head(reference)?,
            None => self.revision()?,
        };
        Ok(self.state.borrow().snapshots[&base]
            .tables
            .get(table)
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .collect())
    }

    fn one(&self, table: &str, id: &str, at: Option<&str>) -> Result<Option<String>> {
        Ok(self
            .rows(table, at)?
            .into_iter()
            .find(|(key, _)| key == id)
            .map(|(_, row)| row))
    }

    fn proposals(&self) -> Result<Vec<Proposal>> {
        self.branches()?
            .into_iter()
            .filter(|branch| branch.starts_with("proposal/"))
            .map(|branch| {
                let row = match self.one("metadata", &branch, Some("main"))? {
                    Some(accepted) => accepted,
                    None => self
                        .one("metadata", &branch, Some(&branch))?
                        .context("proposal row")?,
                };
                Ok(serde_json::from_str(&row)?)
            })
            .collect()
    }

    fn history(&self, at: &str, id: &str) -> Result<Vec<HistoryEntry>> {
        let mut history = vec![];
        let mut previous = None;
        for entry in self.log(at)? {
            let row = self.one("records", id, Some(&entry.store_revision))?;
            if row != previous {
                if let Some(payload) = &row {
                    history.push(HistoryEntry {
                        store_revision: entry.store_revision,
                        actor: entry.actor,
                        time: entry.time,
                        record: serde_json::from_str(payload)?,
                    });
                }
                previous = row;
            }
        }
        Ok(history)
    }

    fn log(&self, at: &str) -> Result<Vec<LogEntry>> {
        let lineage = self.lineage(at)?;
        let state = self.state.borrow();
        Ok(lineage
            .iter()
            .map(|revision| state.snapshots[revision].log.clone())
            .collect())
    }

    fn diff(&self, main: &str, proposal: &str, table: &str) -> Result<Vec<RowChange>> {
        let base = self.base_revision(main, proposal)?;
        RowChange::between(
            table,
            self.rows(table, Some(&base))?,
            self.rows(table, Some(proposal))?,
        )
    }

    fn request_limit(&self) -> Option<usize> {
        None
    }

    fn shared(&self) -> bool {
        false
    }
}

fn text(value: &Value) -> &str {
    value.as_str().unwrap()
}

#[test]
fn hosted_commands_write_read_and_replay() -> Result<()> {
    let memory = Memory::new()?;
    let run = |args: &[&str]| memory.command(args);
    let dir = tempfile::tempdir()?;
    let query = dir.path().join("query.json");
    fs::write(
        &query,
        r#"{"op":"compare","field":"status","cmp":"eq","value":"current"}"#,
    )?;
    let create = [
        "--op-id", "first", "new", "page", "--title", "First", "--body", "original",
    ];
    let first = run(&create)?;
    assert_eq!(run(&create)?, first);
    let mut altered = create;
    altered[7] = "different";
    assert!(
        run(&altered)
            .unwrap_err()
            .to_string()
            .contains("different arguments")
    );
    let first = text(&first["data"]["id"]);

    let second = run(&["new", "page", "--title", "Second", "--body", "linked"])?;
    let second = text(&second["data"]["id"]);
    let linked = run(&[
        "link",
        first,
        "cites",
        second,
        "--expect",
        "1",
        "--expect-to",
        "1",
    ])?;
    assert_eq!(linked["data"]["records"][first], 2);
    let preview = run(&[
        "--dry-run",
        "unlink",
        first,
        "cites",
        second,
        "--expect",
        "2",
    ])?;
    assert_eq!(preview["data"]["dry_run"], true);
    assert_eq!(preview["revision"], linked["revision"]);
    let body = dir.path().join("body.md");
    fs::write(&body, "revised content")?;
    run(&[
        "edit",
        first,
        "--expect",
        "2",
        "--body-file",
        body.to_str().unwrap(),
    ])?;
    run(&["status", first, "current", "--expect", "3"])?;
    let shown = run(&["show", first])?;
    assert_eq!(shown["data"]["record"]["body"], "revised content");
    assert_eq!(shown["data"]["record"]["status"], "current");
    assert_eq!(shown["data"]["edges"][0]["to"], second);
    assert_eq!(
        shown["consumed"],
        json!({
            "store_id":"in-memory",
            "revision":shown["revision"],
            "schema_revision":memory.graph(None)?.schema.revision(),
            "records":{first:4},
        })
    );
    assert_eq!(run(&["list"])?["data"].as_array().unwrap().len(), 2);
    assert_eq!(run(&["search", "revised"])?["data"][0]["id"], first);
    assert_eq!(
        run(&["query", "--file", query.to_str().unwrap()])?["data"]["items"][0]["id"],
        first
    );
    assert!(
        run(&["walk", first, "--full"])?["data"]
            .to_string()
            .contains(second)
    );
    assert_eq!(run(&["context", first])?["data"]["items"][0]["id"], first);
    assert!(run(&["prime"])?["data"]["guide"].is_object());
    assert_eq!(
        run(&["history", first])?["data"].as_array().unwrap().len(),
        4
    );
    assert_eq!(run(&["lint"])?["data"]["errors"], json!([]));

    let before = text(&shown["revision"]);
    assert!(
        run(&[
            "label",
            "move",
            first,
            "stable",
            "--to",
            before,
            "--expect-absent"
        ])
        .unwrap_err()
        .to_string()
        .contains("require --role human")
    );
    run(&[
        "--role",
        "human",
        "label",
        "move",
        first,
        "stable",
        "--to",
        before,
        "--expect-absent",
    ])?;
    assert_eq!(
        run(&["label", "list", first])?["data"]["labels"]["stable"],
        before
    );
    run(&["unlink", first, "cites", second, "--expect", "4"])?;
    assert_eq!(run(&["show", first])?["data"]["edges"], json!([]));
    assert_eq!(
        run(&["show", first, "--label", "stable"])?["consumed"]["records"][first],
        4
    );

    let batch = dir.path().join("batch.json");
    fs::write(
        &batch,
        serde_json::to_vec(&json!([
            {"op":"link","from":first,"rel":"tracked_by","to":"ticket:123","expect":5}
        ]))?,
    )?;
    run(&["batch", batch.to_str().unwrap()])?;
    assert_eq!(
        run(&["show", first])?["data"]["related_work"][0]["reference"],
        "work://example/123"
    );
    let context = run(&["context", "--bead", "ticket:123"])?;
    assert_eq!(
        context["data"]["items"][0]["reference"],
        "work://example/123"
    );
    assert!(context["consumed"]["records"][first].is_u64());
    Ok(())
}

fn apply_schema(memory: &Memory, schema: &Schema) -> Result<String> {
    let file = tempfile::NamedTempFile::new()?;
    fs::write(file.path(), serde_yaml::to_string(schema)?)?;
    let current = memory.graph(Some("main"))?.schema.revision();
    let proposed = memory.command(&[
        "schema",
        "apply",
        file.path().to_str().unwrap(),
        "--expect",
        &current,
    ])?;
    Ok(text(&proposed["data"]["branch"]).into())
}

fn accept(memory: &Memory, branch: &str, token: &str) -> Result<Value> {
    memory.command(&[
        "--role",
        "human",
        "review",
        "accept",
        branch,
        "--review-token",
        token,
    ])
}

#[test]
fn hosted_proposals_bind_revisions_and_allocate_aliases() -> Result<()> {
    let memory = Memory::new()?;
    let mut schema = memory.graph(None)?.schema;
    schema.kinds.get_mut("page").unwrap().alias_sequence = Some(AliasSequence {
        prefix: "PAGE-".into(),
        width: 3,
    });
    let branch = apply_schema(&memory, &schema)?;
    assert_eq!(memory.command(&["proposals"])?["data"][0]["branch"], branch);
    let drafted = memory.command(&[
        "--proposal",
        &branch,
        "new",
        "page",
        "--title",
        "Review to land",
        "--body",
        "",
    ])?;
    let drafted_id = text(&drafted["data"]["id"]);
    assert!(drafted["data"]["allocated_aliases"].is_null());
    let inspected = memory.command(&["review", &branch])?;
    assert_eq!(
        inspected["data"]["configuration_changes"][0]["id"],
        "ontology"
    );
    let stale = text(&inspected["data"]["review_token"]);
    memory.command(&["new", "page", "--title", "Advance main", "--body", ""])?;
    let main = memory.head("main")?;
    assert!(
        accept(&memory, &branch, stale)
            .unwrap_err()
            .to_string()
            .contains("stale review token")
    );
    assert_eq!(memory.head("main")?, main);
    let inspected = memory.command(&["review", &branch])?;
    let token = text(&inspected["data"]["review_token"]);
    let accepted = accept(&memory, &branch, token)?;
    assert_eq!(accepted["data"]["proposal"]["status"], "accepted");
    assert_eq!(
        accepted["data"]["allocated_aliases"][drafted_id],
        "PAGE-001"
    );
    assert_eq!(
        memory.command(&["show", "PAGE-001"])?["data"]["record"]["id"],
        drafted_id
    );
    assert_eq!(
        memory.command(&["schema", "show"])?["data"]["schema_revision"],
        schema.revision()
    );
    let landed = memory.command(&["new", "page", "--title", "Sequenced", "--body", ""])?;
    let id = text(&landed["data"]["id"]);
    assert_eq!(landed["data"]["allocated_aliases"][id], "PAGE-002");
    assert_eq!(
        memory.command(&["show", "PAGE-002"])?["data"]["record"]["id"],
        id
    );

    schema.instructions = "On this proposal only".into();
    let branch = apply_schema(&memory, &schema)?;
    let drafted = memory.command(&[
        "--proposal",
        &branch,
        "new",
        "page",
        "--title",
        "Draft",
        "--body",
        "",
    ])?;
    let id = text(&drafted["data"]["id"]);
    assert_eq!(
        memory.command(&["--proposal", &branch, "show", id])?["data"]["record"]["title"],
        "Draft"
    );
    assert!(memory.command(&["show", id]).is_err());
    let main = memory.head("main")?;
    let rejected = memory.command(&[
        "--role",
        "human",
        "review",
        "reject",
        &branch,
        "--reason",
        "Out of scope",
    ])?;
    assert_eq!(rejected["data"]["proposal"]["status"], "rejected");
    assert_eq!(memory.head("main")?, main);
    assert!(memory.command(&["show", id]).is_err());
    Ok(())
}

#[test]
fn hosted_review_checks_only_new_merged_guards() -> Result<()> {
    let memory = Memory::new()?;
    let requirement = |id: &str| Requirement {
        id: id.into(),
        owners: BTreeSet::from(["someone-else".into()]),
        human: true,
    };
    let historical = ChangeSet::from(Change::put(
        "metadata",
        "guard:historical",
        &vec![requirement("historical-record")],
    )?);
    memory.commit(&historical, "Historical guard", "system")?;
    let main = memory.head("main")?;
    let mut schema = memory.graph(None)?.schema;
    schema.instructions = "Review candidate".into();
    let branch = apply_schema(&memory, &schema)?;
    let guard = ChangeSet::from(Change::put(
        "metadata",
        "guard:owner",
        &vec![requirement("fixture-record")],
    )?);
    memory.commit(&guard, "Retain original guard", "system")?;
    let inspected = memory.command(&["review", &branch])?;
    let proposed = memory.head(&branch)?;
    let token = text(&inspected["data"]["review_token"]);
    assert!(
        accept(&memory, &branch, token)
            .unwrap_err()
            .to_string()
            .contains("requires pre-change owner")
    );
    assert_eq!(memory.head("main")?, main);
    assert_eq!(memory.head(&branch)?, proposed);

    // Clear the new requirement on the same proposal. The historical guard
    // still exists on main and does not participate in this acceptance.
    memory.select_branch(&branch)?;
    let no_requirements = ChangeSet::from(Change::put(
        "metadata",
        "guard:owner",
        &Vec::<Requirement>::new(),
    )?);
    memory.commit(&no_requirements, "Clear proposal requirement", "system")?;
    let inspected = memory.command(&["review", &branch])?;
    accept(&memory, &branch, text(&inspected["data"]["review_token"]))?;
    assert_eq!(memory.graph(Some("main"))?.schema, schema);
    Ok(())
}

#[test]
fn hosted_refuses_dolt_commands_and_editor_before_selecting() -> Result<()> {
    let memory = Memory::new()?;
    let mut schema = memory.graph(None)?.schema;
    schema.instructions = "Keep the current selection".into();
    let selected = apply_schema(&memory, &schema)?;
    let main = memory.head("main")?;
    let heads = memory.state.borrow().heads.clone();
    for (name, args) in [
        ("init", &["init"][..]),
        ("migrate", &["migrate"][..]),
        ("backup", &["backup", "create", "--out", "unused"][..]),
        ("recover", &["recover", "operation"][..]),
        ("beads", &["beads", "list"][..]),
        ("import", &["import", "profiles", "list"][..]),
        ("render", &["render", "--out", "unused"][..]),
        ("verify-export", &["verify-export", "--dir", "unused"][..]),
        ("serve", &["serve"][..]),
        ("doctor", &["doctor"][..]),
        ("consumed", &["consumed"][..]),
        ("--connection", &["--connection", "unused", "list"][..]),
        (
            "opening an editor",
            &["new", "page", "--title", "Refused", "--editor"][..],
        ),
        (
            "opening an editor",
            &["edit", "unknown", "--expect", "1", "--editor"][..],
        ),
    ] {
        let error = memory.command(args).unwrap_err().to_string();
        assert_eq!(error, format!("hosted store does not support {name}"));
        assert_eq!(memory.state.borrow().selected, selected);
        assert_eq!(memory.state.borrow().heads, heads);
    }
    let removed = memory.command(&["stale"]).unwrap_err().to_string();
    assert!(removed.starts_with("document-specific commands were removed in 0.2.0"));
    assert_eq!(memory.head("main")?, main);
    Ok(())
}

type Verification = (String, String, Role, String, String);

struct Verifier {
    refuse: bool,
    requests: RefCell<Vec<Verification>>,
}

impl CredentialVerifier for Verifier {
    fn verify(
        &self,
        request: &VerificationRequest<'_>,
        credential: &[u8],
    ) -> std::result::Result<(), CredentialRefusal> {
        assert_eq!(credential, b"credential");
        self.requests.borrow_mut().push((
            request.tenant.to_string(),
            request.actor.into(),
            request.claimed_role,
            request.op_id.into(),
            request.request_fingerprint.into(),
        ));
        if self.refuse {
            Err(CredentialRefusal::RoleDenied)
        } else {
            Ok(())
        }
    }
}

#[test]
fn hosted_credentials_bind_the_store_and_effective_body() -> Result<()> {
    let memory = Memory::new()?;
    let created = memory.command(&["new", "page", "--title", "First", "--body", "original"])?;
    let id = text(&created["data"]["id"]);
    let base = memory.head("main")?;
    let mut cli = memory.cli(&[
        "--role", "human", "--op-id", "bound", "edit", id, "--expect", "1", "--body", "new body",
    ]);
    cli.actor = Some("tester".into());
    let call = |verifier: &Verifier| {
        run_on_store(
            &cli,
            &memory,
            &memory.work,
            &memory.tenant,
            Some(verifier),
            Some(b"credential"),
        )
    };
    let refused = Verifier {
        refuse: true,
        requests: RefCell::new(vec![]),
    };
    assert!(
        call(&refused)
            .unwrap_err()
            .to_string()
            .contains("credential_refused")
    );
    assert_eq!(memory.head("main")?, base);
    assert!(
        memory
            .rows("operations", None)?
            .iter()
            .all(|(key, _)| key != "bound")
    );
    let accepts = Verifier {
        refuse: false,
        requests: RefCell::new(vec![]),
    };
    call(&accepts)?;
    let requests = accepts.requests.borrow();
    let [(tenant, actor, role, op_id, fingerprint)] = requests.as_slice() else {
        panic!("expected one verification request");
    };
    assert_eq!(
        (tenant.as_str(), actor.as_str(), *role, op_id.as_str()),
        ("hosted-test", "tester", Role::Human, "bound")
    );
    assert_eq!(requests.as_slice(), refused.requests.borrow().as_slice());
    assert!(memory.receipt("bound", fingerprint)?.is_some());
    assert_eq!(
        memory.command(&["show", id])?["data"]["record"]["body"],
        "new body"
    );
    Ok(())
}

#[test]
fn hosted_stdio_child() -> Result<()> {
    use std::io::IsTerminal;

    let Some(mode) = std::env::var_os("SCROLLS_HOSTED_TEST_STDIO") else {
        return Ok(());
    };
    let memory = Memory::new()?;
    if mode == "terminal" {
        assert!(std::io::stdin().is_terminal());
        let created =
            memory.command(&["new", "page", "--title", "Terminal", "--body", "initial"])?;
        let id = text(&created["data"]["id"]);
        let err = memory.command(&["edit", id, "--expect", "1"]).unwrap_err();
        assert_eq!(
            err.to_string(),
            "hosted store does not support opening an editor"
        );
        assert_eq!(memory.head("main")?, text(&created["revision"]));
        let shown = memory.command(&["show", id])?;
        assert_eq!(shown["consumed"]["records"][id], 1);
    } else {
        assert!(!std::io::stdin().is_terminal());
        let created = memory.command(&["new", "page", "--title", "Piped", "--body-file", "-"])?;
        let id = text(&created["data"]["id"]);
        assert_eq!(
            memory.command(&["show", id])?["data"]["record"]["body"],
            "from standard input\n"
        );
    }
    assert_eq!(fs::read_dir(".")?.count(), 0);
    Ok(())
}

#[test]
fn hosted_stdin_and_terminal_reads_create_no_files() -> Result<()> {
    use std::{
        io::Write,
        os::fd::{FromRawFd, OwnedFd},
        process::{Command, Stdio},
    };

    let directory = tempfile::tempdir()?;
    let child = |mode| {
        let mut command = Command::new(std::env::current_exe().unwrap());
        command
            .current_dir(directory.path())
            .args(["--exact", "hosted_stdio_child", "--nocapture"])
            .env("SCROLLS_HOSTED_TEST_STDIO", mode);
        command
    };

    // A real terminal exercises the interactive edit path without changing the
    // parent test runner's standard input or working directory.
    let mut master = -1;
    let mut slave = -1;
    // SAFETY: Both output pointers are live. Optional input pointers are null.
    let opened = unsafe {
        libc::openpty(
            &mut master,
            &mut slave,
            std::ptr::null_mut(),
            std::ptr::null(),
            std::ptr::null(),
        )
    };
    if opened != 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    // SAFETY: openpty returned two distinct, owned file descriptors.
    let (_master, slave) = unsafe { (OwnedFd::from_raw_fd(master), OwnedFd::from_raw_fd(slave)) };
    let output = child("terminal").stdin(Stdio::from(slave)).output()?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stdout)
    );

    let mut piped = child("pipe")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()?;
    piped
        .stdin
        .take()
        .context("child stdin")?
        .write_all(b"from standard input\n")?;
    let output = piped.wait_with_output()?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stdout)
    );
    Ok(())
}
