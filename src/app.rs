use crate::{
    cli::*,
    credential::{Authorization, CredentialVerifier},
    hosted::{self, Command as KnowledgeCommand, Inputs, Mode, ReadMetadata, actor},
    model::*,
    policy,
    review::{OperationContext, dry_run_result, receipt_changes, wrap, wrap_at},
    storage::{self, Store},
    store::{Change, ChangeSet, KnowledgeStore},
    work_ref::Adapter,
};
use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use std::{fs, io::Write, process::Command};

fn edit_in_editor(initial: &str) -> Result<String> {
    let editor = std::env::var("VISUAL")
        .or_else(|_| std::env::var("EDITOR"))
        .context("set VISUAL/EDITOR or pass --body-file")?;
    let words = shell_words::split(&editor)?;
    let Some((program, args)) = words.split_first() else {
        bail!("empty editor")
    };
    let mut file = tempfile::Builder::new().suffix(".md").tempfile()?;
    file.write_all(initial.as_bytes())?;
    if !Command::new(program)
        .args(args)
        .arg(file.path())
        .status()?
        .success()
    {
        bail!("editor failed; no write committed")
    }
    Ok(fs::read_to_string(file.path())?)
}

struct DoltInputs {
    command: Inputs,
    imported: Option<crate::import::Imported>,
    publication_revision: Option<String>,
}

fn operation_inputs(cli: &Cli, graph: Option<&Graph>) -> Result<DoltInputs> {
    let imported = if let Cmd::Import {
        command: ImportCommand::Markdown { dir, rev },
    } = &cli.command
    {
        Some(crate::import::import(dir, rev, actor(cli)?)?)
    } else {
        None
    };
    let command = hosted::read_inputs(
        cli,
        graph,
        Some(edit_in_editor),
        imported.as_ref().map(|i| i.info.commit.as_str()),
    )?;
    Ok(DoltInputs {
        command,
        imported,
        publication_revision: None,
    })
}

fn authorization_inputs(cli: &Cli) -> Result<DoltInputs> {
    let publication = match &cli.command {
        Cmd::Beads {
            command: command @ BeadsCommand::Publish(_),
        } => Some(command),
        _ => None,
    };
    if publication.is_none() && hosted::authorization_record(cli).is_none() {
        return operation_inputs(cli, None);
    }

    // These commands need a snapshot for authorization input. Opening for
    // writes can run recovery, so inspect the committed revision read-only.
    let store = if let Some(connection) = &cli.connection {
        Store::open_shared(connection, &cli.store)?
    } else {
        Store::open_readonly(&cli.store, &cli.dolt)?
    };
    let revision = store.head(cli.proposal.as_deref().unwrap_or("main"))?;
    if let Some(command) = publication {
        let mut inputs = operation_inputs(cli, None)?;
        inputs.command.hash =
            crate::beads::publication_fingerprint(command, actor(cli)?, &revision)?;
        inputs.publication_revision = Some(revision);
        return Ok(inputs);
    }

    let graph = store.graph_at(&revision)?;
    drop(store);
    let mut inputs = operation_inputs(cli, Some(&graph))?;
    inputs.command.bind_record(cli, Some(&graph))?;
    Ok(inputs)
}

fn authorize_command(cli: &Cli, authorization: &Authorization<'_>, op: &str) -> Result<Role> {
    if !authorization.requires_verification() {
        return Ok(cli.role);
    }
    let inputs = operation_inputs(cli, None)?;
    authorization.role(op, &inputs.command.hash, cli.dry_run, None)
}

fn authorize_import(
    context: &mut crate::review::OperationContext,
    authorization: &Authorization<'_>,
) -> Result<()> {
    context.role = authorization.role(&context.op_id, &context.args_hash, context.dry_run, None)?;
    Ok(())
}

/// Run a parsed command against the host's opened store and work-reference adapter.
/// The host supplies the tenant and retains the backend's operation lock or transaction.
/// Human and controller claims require a credential when a verifier is present.
/// Read responses carry consumption information for the host's event log.
pub fn run_on_store(
    cli: &Cli,
    store: &dyn KnowledgeStore,
    work: &dyn Adapter,
    tenant: &TenantId,
    verifier: Option<&dyn CredentialVerifier>,
    credential: Option<&[u8]>,
) -> Result<Value> {
    hosted::run(cli, store, work, tenant, verifier, credential)
}

pub fn run(cli: &Cli) -> Result<Value> {
    run_with_verifier(cli, &DEFAULT_TENANT, None, None)
}

/// Run a command on local or shared Dolt with an optional verifier and credential.
/// Dolt serves only `DEFAULT_TENANT`. Use [`run_on_store`] for an opened backend.
pub fn run_with_verifier(
    cli: &Cli,
    tenant: &TenantId,
    verifier: Option<&dyn CredentialVerifier>,
    credential: Option<&[u8]>,
) -> Result<Value> {
    Store::require_tenant(tenant)?;
    let (authorization, op) = hosted::authorize(cli, tenant, verifier, credential)?;
    if let Cmd::Backup { command } = &cli.command {
        authorize_command(cli, &authorization, &op)?;
        return storage::backup::run(cli, command);
    }
    if cli.connection.is_some() {
        storage::shared::check_command(cli)?;
    } else if matches!(cli.command, Cmd::Recover { .. }) {
        bail!("recover is a shared-store command; use --connection");
    }
    hosted::check_label_move(cli)?;
    if let Cmd::Import { command } = &cli.command {
        if handles_markdown_import(command)? {
            return run_markdown_import(cli, command, &authorization, tenant, &op);
        }
        if !matches!(command, ImportCommand::Markdown { .. }) {
            return run_source_import(cli, command, &authorization, tenant, &op);
        }
    }
    hosted::reject_removed(cli)?;
    let initial_schema = if let Cmd::Init { schema, .. } = &cli.command {
        let mut s = schema
            .as_ref()
            .map(|p| {
                fs::read_to_string(p)
                    .map_err(anyhow::Error::from)
                    .and_then(|v| crate::schema::Schema::parse(&v))
            })
            .transpose()?
            .unwrap_or_default();
        s.resolve_pins(&Graph::default())?;
        Some(s)
    } else {
        None
    };
    let init = initial_schema.is_some();
    if cli.command.mutation() {
        actor(cli)?;
    }
    let mut prepared = None;
    let init_context = if let Some(schema) = &initial_schema {
        if let Some(connection) = &cli.connection {
            let (op, hash) = storage::shared::initialization_identity(cli, schema)?;
            let role = authorization.role(op, &hash, cli.dry_run, None)?;
            let context = cli.operation_context(tenant, op, &hash, role)?;
            return storage::shared::initialize_with_context(cli, connection, schema, &context);
        }
        let hash = digest(serde_json::to_vec(
            &json!({"command":"init","schema":initial_schema,"actor":cli.actor,"role":cli.role}),
        )?);
        let role = authorization.role(&op, &hash, cli.dry_run, None)?;
        Some(cli.operation_context(tenant, &op, &hash, role)?)
    } else {
        None
    };
    let migration_context = if matches!(cli.command, Cmd::Migrate) {
        let hash = digest(serde_json::to_vec(
            &json!({"command":"migrate","actor":cli.actor,"role":cli.role}),
        )?);
        let role = authorization.role(&op, &hash, cli.dry_run, None)?;
        Some(cli.operation_context(tenant, &op, &hash, role)?)
    } else {
        None
    };
    let role = if let Some(context) = init_context.as_ref().or(migration_context.as_ref()) {
        context.role
    } else if authorization.requires_verification() {
        let inputs = authorization_inputs(cli)?;
        let role = inputs.command.verify(cli, &authorization, &op)?;
        prepared = Some(inputs);
        role
    } else {
        cli.role
    };
    if let Cmd::Init {
        expect_base,
        expect_schema,
        ..
    } = &cli.command
    {
        anyhow::ensure!(
            expect_base.is_none() && expect_schema.is_none(),
            "initialization expectations require --connection"
        );
    }
    if init && cli.dry_run {
        return Ok(
            json!({"schema_version":2,"ok":true,"data":{"dry_run":true,"store":cli.store,"dolt_version":storage::DOLT_VERSION}}),
        );
    }
    if let Cmd::VerifyExport { dir } = &cli.command {
        ensure!(
            cli.proposal.is_none(),
            "verify-export reads the ref from the manifest"
        );
        let store = if let Some(connection) = &cli.connection {
            Store::open_shared(connection, &cli.store)?
        } else {
            Store::open_readonly(&cli.store, &cli.dolt)?
        };
        let report = crate::render::verify_export(&store, tenant, dir)?;
        let mut response = wrap_at(json!(report), &report.reference, &report.revision);
        if !report.mismatches.is_empty() {
            response["ok"] = json!(false);
            response["error"] =
                json!({"message":"export verification failed; inspect data.mismatches"});
        }
        return Ok(response);
    }
    let store = if let Some(connection) = &cli.connection {
        let recovery = match &cli.command {
            Cmd::Recover { operation, .. } => Some(operation.as_str()),
            _ if cli.command.mutation() && !cli.dry_run => cli.op_id.as_deref(),
            _ => None,
        };
        if let Some(op) = recovery {
            Store::open_shared_recovery(connection, &cli.store, op)?
        } else {
            Store::open_shared(connection, &cli.store)?
        }
    } else {
        Store::open(&cli.store, &cli.dolt, init)?
    };
    let branch = hosted::select_branch(cli, &store)?;
    let selected_format = store
        .one::<u32>("metadata", "schema")?
        .context("missing store format")?;
    if selected_format > if store.is_shared() { 5 } else { 4 } {
        bail!("unsupported store format {selected_format}; use a newer Scrolls writer");
    }
    if let Cmd::Render { out, format } = &cli.command {
        let revision = store.revision()?;
        let snapshot = crate::render::ExportSnapshot::read(&store, tenant, branch, &revision)?;
        let local = if store.is_shared() {
            crate::beads::Local::default()
        } else {
            crate::beads::Local::load(&store.root)?
        };
        let data = snapshot.write(out, *format, cli.dry_run, &local)?;
        let mut response = wrap_at(data, branch, &revision);
        if store.is_shared() {
            response["consumed"] = json!({
                "store_id": snapshot.store_id,
                "revision": revision,
                "schema_revision": snapshot.graph.schema.revision(),
                "records": snapshot.graph.records.iter().map(|(id, record)| (id, record.revision)).collect::<std::collections::BTreeMap<_,_>>(),
            });
        }
        return Ok(response);
    }
    if let Some(context) = init_context {
        if branch != "main" {
            bail!("init operates on main")
        }
        if let Some(result) = KnowledgeStore::receipt(&store, &op, &context.args_hash)? {
            return wrap(&store, result, branch);
        }
        let result = json!({"store":store.root,"store_id":store.one::<String>("metadata","store_id")?,"dolt_version":storage::DOLT_VERSION,"op_id":op});
        let requested = initial_schema.as_ref().unwrap();
        let active: crate::schema::Schema = store.one("metadata", "ontology")?.unwrap_or_default();
        if requested != &active
            && (!store.graph()?.records.is_empty()
                || !store.rows::<Value>("operations")?.is_empty())
        {
            bail!("existing store configuration differs; use schema apply FILE --expect REV");
        }
        let mut changes = ChangeSet::from(Change::put("metadata", "ontology", requested)?);
        changes.extend(receipt_changes(&context, &result)?);
        store.commit(&changes, "initialize store receipt", actor(cli)?)?;
        return wrap(&store, result, branch);
    }
    if matches!(cli.command, Cmd::Doctor) {
        let graph = store.graph()?;
        let policy = if verifier.is_some() {
            "host credential verification for human and controller roles"
        } else {
            "cooperative client roles; not authenticated identity"
        };
        return wrap(
            &store,
            json!({
                "schema_version": selected_format,
                "store_id": store.one::<String>("metadata", "store_id")?,
                "tenant": store.tenant().as_str(),
                "dolt_version": storage::DOLT_VERSION,
                "shared_query_bytes": store.shared_query_limit(),
                "clean": true,
                "import_sources": graph.import_sources,
                "import_health": crate::source_import::health(&graph, &store.import_files()?)?,
                "markdown_health": crate::markdown_import::health(&store, &graph, None)?,
                "branches": store.branches()?,
                "import": store.one::<ImportInfo>("metadata", "import")?,
                "policy": policy,
            }),
            branch,
        );
    }
    // Schema checks are branch-specific: historical proposal branches remain readable.
    let schema = store
        .one::<u32>("metadata", "schema")?
        .context("missing store schema")?;
    if let Some(context) = migration_context {
        if branch != "main" {
            bail!("migrate operates on main");
        }
        if let Some(result) = KnowledgeStore::receipt(&store, &op, &context.args_hash)? {
            return wrap(&store, result, branch);
        }
        if schema == 4 {
            return wrap(
                &store,
                json!({"schema_version":4,"already_current":true}),
                branch,
            );
        }
        if store.proposals()?.iter().any(|p| p.status == "pending") {
            bail!("accept or reject pending proposals before migration");
        }
        let store_id = store
            .one::<String>("metadata", "store_id")?
            .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
        let result = json!({"schema_version":4,"store_id":store_id,"op_id":op});
        if cli.dry_run {
            return wrap(&store, dry_run_result(result), branch);
        }
        let mut changes = ChangeSet::from(Change::put("metadata", "schema", &4)?);
        if schema < 3 {
            changes.push(Change::put(
                "metadata",
                "ontology",
                &crate::schema::Schema::default(),
            )?);
        }
        changes.push(Change::put("metadata", "store_id", &store_id)?);
        // Translate legacy diagnostics from preserved import originals, never
        // from current records (which could contain new violations).
        if schema < 3 && store.one::<ImportInfo>("metadata", "import")?.is_some() {
            let current = store.graph()?;
            let mut original = Graph::default();
            for record in current.records.values() {
                if let Some(value) = &record.original {
                    let record: Record = serde_json::from_value(value.clone())?;
                    original.records.insert(record.id.clone(), record);
                }
            }
            original.edges = store
                .one::<Vec<Edge>>("metadata", "import_edges")?
                .unwrap_or_default()
                .into_iter()
                .map(|e| (e.key(), e))
                .collect();
            let mut debt = policy::lint(&original, &crate::beads::Local::default());
            debt.extend(policy::lint_routing(
                &store
                    .one::<Value>("metadata", "routing")?
                    .unwrap_or(json!({})),
            ));
            changes.push(Change::put("metadata", "validation_debt", &debt)?);
        }

        for rel in ["related_work", "implemented_by", "produced_by"] {
            changes.push(Change::put(
                "registry",
                &format!("rel:{rel}"),
                &json!({"relation":rel,"requires_why":false}),
            )?);
        }
        changes.extend(receipt_changes(&context, &result)?);
        store.migrate_format4(&changes.to_sql(), actor(cli)?)?;
        return wrap(&store, result, branch);
    }
    if schema < 4 && cli.command.mutation() && !matches!(cli.command, Cmd::Review { .. }) {
        bail!(
            "store format {schema} is read-only; resolve pending proposals, then run scrolls migrate"
        );
    }
    let local = if store.is_shared() {
        crate::beads::Local::default()
    } else {
        crate::beads::Local::load(&store.root)?
    };
    let before = store.graph()?;
    if let Cmd::Beads { command } = &cli.command {
        if schema < 2 {
            bail!("Beads integration requires scrolls migrate");
        }
        if matches!(command, BeadsCommand::Publish(_)) {
            actor(cli)?;
            if let Some(revision) = prepared
                .as_ref()
                .and_then(|inputs| inputs.publication_revision.as_deref())
            {
                ensure!(
                    store.revision()? == revision,
                    "store revision changed after credential verification"
                );
            }
        }
        let request = crate::beads::Request {
            dry_run: cli.dry_run,
            actor: cli.actor.as_deref(),
            op_id: Some(&op),
            proposal: cli.proposal.as_deref(),
            command,
        };
        let data = crate::beads::run(&store, &store.root, &before, &request)?;
        let failed = data["failed"].as_u64().unwrap_or(0) > 0;
        let mut result = wrap(&store, data, branch)?;
        if failed {
            result["ok"] = json!(false);
            result["error"] =
                json!({"message":"some Beads operations failed; inspect data.results"});
        }
        return Ok(result);
    }

    let metadata = ReadMetadata::load(&store)?;
    let inputs = match prepared {
        Some(inputs) => inputs,
        None => operation_inputs(cli, Some(&before))?,
    };
    let context = inputs.command.context(cli, tenant, &op, role, &before)?;
    let audit = |revision: &str, consumed: &[String]| {
        store.audit(
            &cli.session,
            cli.actor.as_deref().unwrap_or("reader"),
            revision,
            &serde_json::to_string(&cli.command)?,
            consumed,
        )
    };
    let command = KnowledgeCommand {
        cli,
        store: &store,
        branch,
        work: &local,
        mode: if store.is_shared() {
            Mode::Shared
        } else {
            Mode::Local
        },
        resolve_work: &|reference| Ok(local.resolve(reference)?.uri()),
        audit: (!store.is_shared()).then_some(&audit),
    };
    if matches!(cli.command, Cmd::Recover { resume: true, .. }) {
        return store.recover(&context);
    }
    if matches!(cli.command, Cmd::Recover { .. } | Cmd::Import { .. }) {
        if let Some(result) = command.replay(&before, &context, &inputs.command)? {
            return Ok(result);
        }
        if matches!(cli.command, Cmd::Recover { .. }) {
            return store.recover(&context);
        }
        return import_legacy(
            cli,
            &store,
            &before,
            &context,
            branch,
            metadata.import,
            inputs.imported.context("missing legacy import input")?,
        );
    }
    if let Cmd::Consumed { for_session } = &cli.command {
        let revision = store.revision()?;
        let _: Option<String> = store.one("metadata", "store_id")?;
        let path = store.root.join("consumed.jsonl");
        let mut rows = vec![];
        if path.exists() {
            for line in fs::read_to_string(path)?.lines() {
                let row: Value = serde_json::from_str(line)
                    .context("consumption audit damaged; preserve it before recovery")?;
                if for_session.as_ref().is_none_or(|s| row["session"] == *s) {
                    rows.push(row)
                }
            }
        }
        return Ok(wrap_at(json!(rows), branch, &revision));
    }
    command.run(&before, &context, inputs.command, metadata)
}

fn import_legacy(
    cli: &Cli,
    store: &Store,
    before: &Graph,
    context: &OperationContext,
    branch: &str,
    info: Option<ImportInfo>,
    imported: crate::import::Imported,
) -> Result<Value> {
    if branch != "main" {
        bail!("import only operates on main")
    }
    let op = &context.op_id;
    let bundled = crate::schema::Schema::default();
    if before.schema.kinds != bundled.kinds || before.schema.relations != bundled.relations {
        bail!(
            "Liskov import requires the bundled knowledge schema; custom source adapters are outside this release"
        );
    }

    if let Some(existing) = info {
        if existing.commit != imported.info.commit
            || existing.prefix != imported.info.prefix
            || existing.repository != imported.info.repository
        {
            bail!("changed-source reimport is unsupported in v1; use a fresh store")
        }
        let result = json!({"identical_replay":true,"import":existing,"op_id":op,"branch":branch});
        if cli.dry_run {
            return wrap(store, dry_run_result(result), branch);
        }
        store.commit(
            &receipt_changes(context, &result)?,
            "record identical import replay",
            actor(cli)?,
        )?;
        return wrap(store, result, branch);
    }
    if !before.records.is_empty() {
        bail!("initial import requires an empty store")
    }
    let result = json!({"import":imported.info,"op_id":op,"branch":"main"});
    if cli.dry_run {
        return wrap(store, dry_run_result(result), branch);
    }
    let mut changes = ChangeSet::graph(before, &imported.graph)?;
    for f in &imported.files {
        changes.push(Change::put("source_files", &f.path, f)?);
    }
    changes.push(Change::put("metadata", "import", &imported.info)?);
    changes.push(Change::put("metadata", "routing", &imported.routing)?);
    changes.push(Change::put(
        "metadata",
        "import_edges",
        &imported.graph.edges.values().collect::<Vec<_>>(),
    )?);
    changes.extend(receipt_changes(context, &result)?);
    store.bootstrap(
        &changes,
        &format!("import {} by {}", imported.info.commit, actor(cli)?),
        actor(cli)?,
        &mut || Ok(()),
    )?;
    wrap(store, result, branch)
}
// A shared import retains one locked SQL connection from its first base read
// through publication. Local imports keep their existing read/build/write path.
enum ImportStore<'a> {
    Shared(&'a Store),
    Local(Store),
}
impl std::ops::Deref for ImportStore<'_> {
    type Target = Store;
    fn deref(&self) -> &Store {
        match self {
            Self::Shared(s) => s,
            Self::Local(s) => s,
        }
    }
}
fn shared_import_store(cli: &Cli) -> Result<Option<Store>> {
    cli.connection
        .as_ref()
        .map(|connection| {
            if matches!(
                cli.command,
                Cmd::Import {
                    command: ImportCommand::Apply { .. }
                }
            ) && !cli.dry_run
            {
                Store::open_shared_recovery(
                    connection,
                    &cli.store,
                    cli.op_id
                        .as_deref()
                        .context("import apply requires --op-id ID")?,
                )
            } else {
                Store::open_shared(connection, &cli.store)
            }
        })
        .transpose()
}
fn import_store<'a>(
    cli: &Cli,
    shared: Option<&'a Store>,
    readonly: bool,
) -> Result<ImportStore<'a>> {
    if let Some(s) = shared {
        return Ok(ImportStore::Shared(s));
    }
    ensure!(
        cli.connection.is_none(),
        "shared import session missing; local fallback refused"
    );
    Ok(ImportStore::Local(if readonly {
        Store::open_readonly(&cli.store, &cli.dolt)?
    } else {
        Store::open(&cli.store, &cli.dolt, false)?
    }))
}

fn handles_markdown_import(command: &ImportCommand) -> Result<bool> {
    Ok(match command {
        ImportCommand::Plan {
            command: PlanCommand::Markdown { .. },
        } => true,
        ImportCommand::Apply { plan } => crate::markdown_import::is_markdown_plan(plan)?,
        _ => false,
    })
}
fn import_invocation<'a>(
    cli: &'a Cli,
    tenant: &'a TenantId,
    role: Role,
) -> Result<crate::source_import::Invocation<'a>> {
    Ok(crate::source_import::Invocation {
        tenant,
        actor: cli
            .actor
            .as_deref()
            .context("planning/apply requires --actor")?,
        role,
        op_id: cli.op_id.as_deref(),
        dry_run: cli.dry_run,
        command: serde_json::to_value(&cli.command)?,
    })
}
fn run_source_import(
    cli: &Cli,
    command: &ImportCommand,
    authorization: &Authorization<'_>,
    tenant: &TenantId,
    op: &str,
) -> Result<Value> {
    use crate::source_import::{self, ApplyPreparation, ApplyRequest, PlanRequest};
    let envelope = |data: Value| json!({"schema_version":2,"ok":true,"data":data});
    if let ImportCommand::Profiles { command } = command {
        authorize_command(cli, authorization, op)?;
        return match command {
            ProfileCommand::List => Ok(envelope(
                json!({"profiles":[{"name":"pep","description":"Python Enhancement Proposals"},{"name":"handbook","description":"Markdown handbook"}]}),
            )),
            ProfileCommand::Show { name } => Ok(envelope(
                json!({"name":name,"yaml":crate::profile::bundled(name)?}),
            )),
            ProfileCommand::Validate { file } => {
                let shared = shared_import_store(cli)?;
                let s = import_store(cli, shared.as_ref(), true)?;
                source_import::validate_profile(&*s, file)
            }
        };
    }
    ensure!(
        cli.proposal.is_none(),
        "import only operates on main; omit --proposal"
    );
    let actor = cli
        .actor
        .as_deref()
        .context("planning/apply requires --actor")?;
    ensure!(
        !actor.trim().is_empty() && !actor.contains(['\n', '\r', '<', '>']),
        "invalid actor"
    );
    match command {
        ImportCommand::Plan {
            command:
                PlanCommand::Git {
                    repo,
                    root,
                    rev,
                    source,
                    profile,
                    profile_file,
                    out,
                },
        } => {
            let role = authorize_command(cli, authorization, op)?;
            let shared = shared_import_store(cli)?;
            let text = if let Some(name) = profile {
                crate::profile::bundled(name)?.to_string()
            } else {
                source_import::read_profile(
                    profile_file
                        .as_ref()
                        .context("select --profile or --profile-file")?,
                )?
            };
            let base = {
                let s = import_store(cli, shared.as_ref(), true)?;
                source_import::plan_base(&*s)?
            };
            source_import::plan(
                base,
                PlanRequest {
                    repository: repo,
                    root,
                    revision: rev,
                    source_id: source,
                    profile: &text,
                    out,
                    actor,
                    role,
                    store_directory: cli.connection.is_none().then_some(cli.store.as_path()),
                },
                &crate::beads::Local::default(),
            )
        }
        ImportCommand::Apply { plan } => {
            // Preserve the standalone adapter's connection/plan error ordering.
            let (shared, request) = if authorization.requires_verification() {
                let mut request =
                    ApplyRequest::read(plan, import_invocation(cli, tenant, cli.role)?)?;
                authorize_import(&mut request.context, authorization)?;
                (shared_import_store(cli)?, request)
            } else {
                let shared = shared_import_store(cli)?;
                let request = ApplyRequest::read(plan, import_invocation(cli, tenant, cli.role)?)?;
                (shared, request)
            };
            let prepared = {
                let s = import_store(cli, shared.as_ref(), true)?;
                source_import::prepare_apply(&*s, &request)?
            };
            if let ApplyPreparation::Response(result) = prepared {
                return Ok(result);
            }
            let prepared = prepared.build(&request.plan, &crate::beads::Local::default())?;
            let s = import_store(cli, shared.as_ref(), false)?;
            source_import::apply(&*s, &request, prepared, &crate::beads::Local::default())
        }
        _ => bail!("unsupported import command"),
    }
}
fn run_markdown_import(
    cli: &Cli,
    command: &ImportCommand,
    authorization: &Authorization<'_>,
    tenant: &TenantId,
    op: &str,
) -> Result<Value> {
    use crate::markdown_import::{self, ApplyRequest, PlanRequest};
    let connection = cli
        .connection
        .as_ref()
        .context("editable Markdown plan/apply requires --connection")?;
    ensure!(
        cli.proposal.is_none(),
        "Markdown bootstrap operates on main; omit --proposal"
    );
    // This preliminary check can deny a claim but cannot grant authority.
    ensure!(
        cli.role == Role::Human,
        "Markdown bootstrap requires --role human"
    );
    let actor = cli
        .actor
        .as_deref()
        .context("Markdown planning/apply requires --actor")?;
    ensure!(
        !actor.trim().is_empty() && !actor.contains(['\n', '\r', '<', '>']),
        "invalid actor"
    );
    match command {
        ImportCommand::Plan {
            command:
                PlanCommand::Markdown {
                    dir,
                    rev,
                    git_web_url,
                    out,
                },
        } => {
            let role = authorize_command(cli, authorization, op)?;
            markdown_import::web_url(git_web_url)?;
            let s = Store::open_shared(connection, &cli.store)?;
            markdown_import::plan(
                &s,
                PlanRequest {
                    directory: dir,
                    revision: rev,
                    git_web_url,
                    out,
                    actor,
                    role,
                },
            )
        }
        ImportCommand::Apply { plan } => {
            let mut request = ApplyRequest::read(plan, import_invocation(cli, tenant, cli.role)?)?;
            authorize_import(&mut request.context, authorization)?;
            let s = if cli.dry_run {
                Store::open_shared(connection, &cli.store)?
            } else {
                Store::open_shared_recovery(connection, &cli.store, &request.context.op_id)?
            };
            markdown_import::apply(&s, &request)
        }
        _ => bail!("unsupported editable Markdown command"),
    }
}

#[cfg(test)]
mod import_adapter_tests {
    use super::*;
    use clap::Parser;

    fn error(cli: &Cli) -> String {
        format!("{:#}", run(cli).unwrap_err())
    }

    #[test]
    fn source_import_preserves_validation_and_session_open_order() {
        let directory = tempfile::tempdir().unwrap();
        let plan = directory.path().join("plan.json");
        fs::write(&plan, "{}").unwrap();
        let mut cli =
            Cli::try_parse_from(["scrolls", "import", "apply", plan.to_str().unwrap()]).unwrap();
        cli.actor = None;
        assert_eq!(error(&cli), "planning/apply requires --actor");
        cli.actor = Some("invalid\nactor".into());
        assert_eq!(error(&cli), "invalid actor");
        cli.actor = Some("reader".into());
        cli.proposal = Some("proposal/test".into());
        assert_eq!(error(&cli), "import only operates on main; omit --proposal");
        cli.proposal = None;
        cli.store = directory.path().join("missing-store");
        assert!(error(&cli).starts_with("stale_plan: invalid plan"));
        cli.connection = Some(directory.path().join("missing-connection"));
        assert_eq!(
            error(&cli),
            "shared writes require --op-id for cross-client reconciliation"
        );
        assert!(!cli.store.exists());
    }

    #[test]
    fn markdown_import_preserves_validation_before_opening_shared_store() {
        let directory = tempfile::tempdir().unwrap();
        let mut cli = Cli::try_parse_from([
            "scrolls",
            "import",
            "plan",
            "markdown",
            ".",
            "--rev",
            "HEAD",
            "--git-web-url",
            "invalid",
            "--out",
            "plan.json",
        ])
        .unwrap();
        cli.actor = None;
        assert_eq!(
            error(&cli),
            "editable Markdown plan/apply requires --connection"
        );
        cli.connection = Some(directory.path().join("missing-connection"));
        assert_eq!(error(&cli), "Markdown bootstrap requires --role human");
        cli.role = Role::Human;
        assert_eq!(error(&cli), "Markdown planning/apply requires --actor");
        cli.actor = Some("invalid\nactor".into());
        assert_eq!(error(&cli), "invalid actor");
        cli.actor = Some("reader".into());
        assert_eq!(
            error(&cli),
            "Markdown import requires an explicit https://github.com/OWNER/REPO web URL"
        );
    }
}
