use anyhow::{Context, Result, ensure};
use axum::{
    Json, Router,
    extract::{Path, State},
    http::{HeaderMap, StatusCode},
    routing::{post, put},
};
use muni_audit_protocol::{Action, SIGNATURE_BYTES, wire::MAX_FRAME};
use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::{
    App, Error, Web,
    access::{Access, Permission},
    audit, block,
    store::{self, Operation},
};

const POLICY: &str = "editorial_provenance";
const BATCH: &str = "editorial_batch";
// A portable audit frame carries at most one checkpoint signature. Reserve
// space for the canonical event and checkpoint headers as well as the envelope.
const FRAGMENT_BYTES: usize = MAX_FRAME - SIGNATURE_BYTES - 512;

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
pub struct Mode {
    pub enabled: bool,
    pub epoch: Uuid,
    pub version: u64,
}

pub fn mode(conn: &Connection) -> Result<Mode> {
    store::object(conn, POLICY, "site")?
        .map(|row| row.decode(POLICY))
        .transpose()
        .map(Option::unwrap_or_default)
}

pub fn router() -> Router<App> {
    Router::new()
        .route("/api/provenance", put(set))
        .route("/api/provenance/batches/{id}", post(submit))
}

#[derive(Deserialize)]
struct SetMode {
    enabled: bool,
    expected: Uuid,
}

async fn set(
    State(app): State<App>,
    headers: HeaderMap,
    Json(input): Json<SetMode>,
) -> Web<Json<Mode>> {
    let (user, _) = crate::admin::identity(&app, &headers)?;
    Ok(Json(
        block(move || {
            app.store
                .change(&user, "change editorial provenance", |tx| {
                    Access::load(tx, &user)?.require(Permission::EditorialProvenance)?;
                    let current = mode(tx)?;
                    if current.enabled == input.enabled {
                        return Ok((Vec::new(), current));
                    }
                    ensure!(
                        current.epoch == input.expected,
                        "The provenance policy changed. Reload Settings."
                    );
                    ensure!(
                        audit::identity(tx)?.is_some(),
                        "Initialize public signing to use Full Editorial Provenance"
                    );
                    let next = Mode {
                        enabled: input.enabled,
                        epoch: Uuid::new_v4(),
                        version: current
                            .version
                            .checked_add(1)
                            .context("Editorial policy version overflow")?,
                    };
                    Ok((vec![Operation::put(POLICY, "site", next)?], next))
                })
        })
        .await
        .map_err(Error::administrative)?,
    ))
}

#[derive(Deserialize, Serialize)]
struct Input {
    epoch: Uuid,
    events: Vec<Value>,
}

async fn submit(
    State(app): State<App>,
    Path(id): Path<Uuid>,
    headers: HeaderMap,
    Json(input): Json<Input>,
) -> Web<StatusCode> {
    let (user, _) = crate::admin::identity(&app, &headers)?;
    if id.get_version_num() != 4 {
        return Err(Error::invalid(
            "Expected a random editorial batch identifier",
        ));
    }
    let accepted = block(move || {
        app.store.change(&user, "record editorial input", |tx| {
            crate::access::check(
                Access::load(tx, &user)?.can_edit(),
                "This account cannot edit content",
            )?;
            ensure!(
                !input.events.is_empty(),
                "An editorial batch requires events"
            );
            let id = id.to_string();
            let value = serde_json::to_value(&input)?;
            if let Some(saved) = store::object(tx, BATCH, &id)? {
                ensure!(
                    saved.value == value,
                    "Editorial batch identifier already used"
                );
                return Ok((Vec::new(), true));
            }
            let current = mode(tx)?;
            if !current.enabled || current.epoch != input.epoch {
                return Ok((Vec::new(), false));
            }
            Ok((vec![Operation::put(BATCH, &id, value)?], true))
        })
    })
    .await
    .map_err(Error::administrative)?;
    if accepted {
        Ok(StatusCode::NO_CONTENT)
    } else {
        Err(Error(
            StatusCode::CONFLICT,
            "The Full Editorial Provenance session has ended".into(),
        ))
    }
}

pub fn actions(conn: &Connection, entry: &store::Event) -> Result<Vec<Action>> {
    let mut actions = Vec::new();
    let current = mode(conn)?;
    let mut staged = Vec::new();
    for operation in &entry.changes {
        match operation {
            Operation::Put { kind, id, value } if kind == POLICY && id == "site" => {
                let next: Mode = serde_json::from_value(value.clone())?;
                ensure!(
                    next.enabled != current.enabled
                        && next.epoch != current.epoch
                        && Some(next.version) == current.version.checked_add(1),
                    "Invalid editorial policy transition"
                );
                actions.push(Action::EditorialMode {
                    epoch: next.epoch,
                    enabled: next.enabled,
                });
            }
            Operation::Put { kind, id, value } if kind == BATCH => {
                let input: Input = serde_json::from_value(value.clone())?;
                ensure!(
                    current.enabled && input.epoch == current.epoch && !input.events.is_empty(),
                    "Editorial batch outside the active policy"
                );
                fragments(&mut actions, Uuid::parse_str(id)?, value)?;
            }
            Operation::Put { kind, .. } | Operation::Delete { kind, .. }
                if current.enabled && kind == "edit" =>
            {
                staged.push(operation)
            }
            _ => {}
        }
    }
    if !staged.is_empty() {
        // The journal sequence is stable across replicas. Version-zero UUIDs
        // give server-generated batches a separate space from browser UUIDs.
        let batch = Uuid::from_u128(
            u128::try_from(entry.seq).context("Invalid editorial journal position")?,
        );
        fragments(
            &mut actions,
            batch,
            &json!({"epoch":current.epoch,"operation":entry.operation,"edits":staged}),
        )?;
    }
    Ok(actions)
}

fn fragments(actions: &mut Vec<Action>, batch: Uuid, value: &Value) -> Result<()> {
    let encoded = serde_json::to_vec(value)?;
    let parts = encoded.chunks(FRAGMENT_BYTES);
    let count = parts.len();
    for (index, data) in parts.enumerate() {
        actions.push(Action::EditorialBatch {
            batch,
            part: u64::try_from(index)?,
            last: index + 1 == count,
            data: data.to_vec(),
        });
    }
    Ok(())
}
