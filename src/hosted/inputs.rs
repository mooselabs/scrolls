//! Command input preparation and role verification.
use crate::{
    cli::*,
    credential::{self, Authorization, CredentialVerifier, LabelMove},
    model::*,
    review::OperationContext,
};
use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use std::{
    fs,
    io::{IsTerminal, Read},
};

pub(crate) type Editor = fn(&str) -> Result<String>;

fn body(args: &Body, initial: &str, edit: bool, editor: Option<Editor>) -> Result<(String, bool)> {
    if let Some(b) = &args.body {
        return Ok((b.clone(), true));
    }
    if let Some(path) = &args.body_file {
        if path.as_os_str() != "-" {
            return Ok((fs::read_to_string(path)?, true));
        }
    }
    if args.editor || (edit && std::io::stdin().is_terminal()) {
        return Ok((
            editor.context("hosted store does not support opening an editor")?(initial)?,
            true,
        ));
    }
    if !std::io::stdin().is_terminal() {
        let mut text = String::new();
        std::io::stdin().read_to_string(&mut text)?;
        if !text.is_empty() || args.body_file.is_some() {
            return Ok((text, true));
        }
    }
    Ok((initial.into(), false))
}
pub(crate) fn actor(cli: &Cli) -> Result<&str> {
    let a = cli
        .actor
        .as_deref()
        .context("writes require --actor NAME (or SCROLLS_ACTOR); --role defaults to agent")?;
    if a.trim().is_empty() || a.contains(['\n', '\r', '<', '>']) {
        bail!("actor must be a non-empty single-line name without angle brackets")
    }
    Ok(a)
}
impl Cli {
    pub(crate) fn operation_context(
        &self,
        tenant: &TenantId,
        op: &str,
        hash: &str,
        role: Role,
    ) -> Result<crate::review::OperationContext> {
        use crate::review::{OperationContext, RecoveryRequest, ReviewRequest};
        let review = match &self.command {
            Cmd::Review {
                action,
                review_token,
                reason,
                ..
            } => Some(ReviewRequest {
                action: action.clone(),
                token: review_token.clone(),
                reason: reason.clone(),
            }),
            _ => None,
        };
        let recovery = match &self.command {
            Cmd::Recover {
                operation,
                abandon,
                resume,
                reason,
            } => Some(RecoveryRequest {
                operation: operation.clone(),
                abandon: *abandon,
                resume: *resume,
                reason: reason.clone(),
            }),
            _ => None,
        };
        Ok(OperationContext {
            tenant: tenant.clone(),
            op_id: op.into(),
            args_hash: hash.into(),
            explicit_op_id: self.op_id.is_some(),
            actor: self.actor.clone(),
            role,
            dry_run: self.dry_run,
            command: serde_json::to_value(&self.command)?,
            review,
            recovery,
        })
    }
}

pub(crate) struct Inputs {
    pub(super) body_value: Option<String>,
    pub(super) file_content: Option<String>,
    pub(crate) hash: String,
    pub(super) resolved_record: Option<String>,
}

pub(crate) fn read_inputs(
    cli: &Cli,
    graph: Option<&Graph>,
    editor: Option<Editor>,
    source_commit: Option<&str>,
) -> Result<Inputs> {
    let mut body_value = None;
    let mut body_supplied = true;
    match &cli.command {
        Cmd::New(n) => body_value = Some(body(&n.body, "", false, editor)?.0),
        Cmd::Edit { id, body: b, .. } => {
            let graph = graph.context("edit requires a graph snapshot")?;
            let id = graph.resolve(id)?;
            let (value, supplied) = body(b, &graph.records[&id].body, true, editor)?;
            body_value = Some(value);
            body_supplied = supplied;
        }
        _ => {}
    }
    let file_content = match &cli.command {
        Cmd::Batch { file }
        | Cmd::Schema {
            command: SchemaCommand::Apply { file, .. },
        } => Some(fs::read_to_string(file)?),
        _ => None,
    };
    // Fingerprint effective bodies, not only stdin/file paths. Output flags and op-id are not arguments.
    let mut fingerprint = json!({"command":cli.command,"body":if cli.connection.is_some() && !body_supplied {None} else {body_value.as_ref()},"actor":cli.actor,"role":cli.role,"proposal":cli.proposal,"source_commit":source_commit});
    if let Some(content) = &file_content {
        fingerprint["file_content"] = json!(content);
    }
    if cli.connection.is_some() {
        // Machine-local input locations are not operation identity. Their exact
        // bytes are already included above; a second client can supply its copy.
        fn normalize_paths(value: &mut Value) {
            if let Some(object) = value.as_object_mut() {
                for (key, value) in object {
                    if matches!(key.as_str(), "body_file" | "file") && !value.is_null() {
                        *value = json!("<input-content>");
                    } else {
                        normalize_paths(value);
                    }
                }
            }
        }
        normalize_paths(&mut fingerprint["command"]);
    }
    Ok(Inputs {
        body_value,
        file_content,
        hash: digest(serde_json::to_vec(&fingerprint)?),
        resolved_record: None,
    })
}

pub(crate) fn authorize<'a>(
    cli: &'a Cli,
    tenant: &'a TenantId,
    verifier: Option<&'a dyn CredentialVerifier>,
    credential: Option<&'a [u8]>,
) -> Result<(Authorization<'a>, String)> {
    credential::check_controller(cli.role, verifier, cli.command.moves_label())?;
    let authorization = match verifier {
        Some(verifier) if cli.role != Role::Agent => Authorization::Credentialed {
            tenant,
            actor: actor(cli)?,
            role: cli.role,
            verifier,
            credential: credential
                .context("credential_required: claimed role requires a credential")?,
        },
        _ => Authorization::Cooperative(cli.role),
    };
    let op = cli
        .op_id
        .clone()
        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    Ok((authorization, op))
}
pub(crate) fn authorization_record(cli: &Cli) -> Option<&str> {
    match &cli.command {
        Cmd::Edit { id, .. }
        | Cmd::Label {
            command: LabelCommand::Move { id, .. },
        } => Some(id),
        _ => None,
    }
}

impl Inputs {
    pub(crate) fn bind_record(&mut self, cli: &Cli, graph: Option<&Graph>) -> Result<()> {
        self.resolved_record = authorization_record(cli)
            .zip(graph)
            .map(|(id, graph)| graph.resolve(id))
            .transpose()?;
        Ok(())
    }

    pub(crate) fn verify(
        &self,
        cli: &Cli,
        authorization: &Authorization<'_>,
        op: &str,
    ) -> Result<Role> {
        let label_move = match &cli.command {
            Cmd::Label {
                command: LabelCommand::Move { name, to, .. },
            } => Some(LabelMove {
                record_id: self
                    .resolved_record
                    .as_deref()
                    .context("missing label record")?,
                label: name,
                target_revision: to,
            }),
            _ => None,
        };
        authorization.role(op, &self.hash, cli.dry_run, label_move)
    }

    pub(crate) fn context(
        &self,
        cli: &Cli,
        tenant: &TenantId,
        op: &str,
        role: Role,
        before: &Graph,
    ) -> Result<OperationContext> {
        if let (Cmd::Edit { id, .. }, Some(record)) = (&cli.command, &self.resolved_record) {
            ensure!(
                before.resolve(id)? == *record,
                "edit target changed after credential verification"
            );
        }
        cli.operation_context(tenant, op, &self.hash, role)
    }
}
