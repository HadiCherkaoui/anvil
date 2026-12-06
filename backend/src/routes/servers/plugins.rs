// SPDX-FileCopyrightText: Hadi Cherkaoui <contact@hide.cherkaoui.ch>
//
// SPDX-License-Identifier: AGPL-3.0-or-later

//! `/api/servers/{id}/plugins*` — Paper plugin list editing + apply + WS.
//!
//! Mirrors the `/mods` shape one-for-one: pending edits go into
//! `paper.pending_plugins` (the full desired list staged for apply), and
//! [`POST /plugins/apply`] kicks the shared sync FSM in [`mods_apply`]
//! with [`SyncTarget::Plugins`]. The WS endpoint reuses the same frame
//! shape as `mods/apply/stream` so the frontend phase viewer is shared.

use std::time::Duration;

use axum::Json;
use axum::extract::ws::{CloseFrame, Message, Utf8Bytes, WebSocket, WebSocketUpgrade};
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::Response;
use bytes::Bytes;
use chrono::Utc;
use futures_util::sink::SinkExt as _;
use futures_util::stream::{SplitSink, SplitStream, StreamExt as _};
use serde::Serialize;
use serde_json::json;
use tokio::sync::{oneshot, watch};
use tokio::time::{MissedTickBehavior, interval};

use std::collections::HashSet;

use crate::AppState;
use crate::error::AppError;
use crate::modpack::ModpackHttp;
use crate::modpack::dep_resolver::{ResolveContext, entry_aliases, resolve_required};
use crate::modpack::guard::{UpdateGuard, recent_terminal};
use crate::modpack::modded::ModEntry;
use crate::modpack::mods_apply::{self, SyncTarget};
use crate::modpack::orchestrator::UpdatePhase;
use crate::modpack::paper::Config as PaperConfig;
use crate::routes::servers::create::insert_audit;
use crate::routes::servers::get::fetch_server_row;
use crate::validation::{validate_download_url, validate_mod_filename, validate_sha512_opt};

const HEARTBEAT: Duration = Duration::from_secs(30);

/// Response body for `GET /api/servers/{id}/plugins`.
#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct ListResponse {
    pub plugins: Vec<ModEntry>,
    pub pending_plugins: Vec<ModEntry>,
}

/// `GET /api/servers/{id}/plugins` — current and pending plugin lists.
///
/// # Errors
///
/// - 404 if the server doesn't exist.
/// - 400 `not_paper` if the server isn't a Paper source kind.
#[utoipa::path(
    get,
    path = "/api/servers/{id}/plugins",
    params(("id" = String, Path, description = "server UUID")),
    responses(
        (status = 200, description = "Current and pending plugin lists", body = ListResponse),
        (status = 400, description = "Not a Paper server"),
        (status = 404, description = "Server not found")
    ),
    tag = "plugins"
)]
pub async fn list(
    Path(id): Path<String>,
    State(state): State<AppState>,
) -> Result<Json<ListResponse>, AppError> {
    let cfg = load_paper_cfg(&state, &id).await?;
    Ok(Json(ListResponse {
        plugins: cfg.plugins,
        pending_plugins: cfg.pending_plugins,
    }))
}

/// Response body for `POST /api/servers/{id}/plugins`.
#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct AddResponse {
    pub added: Vec<ModEntry>,
    pub added_count: usize,
}

/// `POST /api/servers/{id}/plugins` — stage adding a plugin to the next apply.
///
/// The full [`ModEntry`] is supplied by the catalog pick; the handler
/// initialises `pending_plugins` from `plugins` if it's the first edit
/// since the last apply, then upserts by filename. Required dependencies
/// are pulled from upstream and appended automatically.
///
/// # Errors
///
/// - 404 if the server doesn't exist.
/// - 400 `not_paper` if the server isn't a Paper source kind.
/// - 400 `mod_filename_invalid` if the filename fails validation.
#[utoipa::path(
    post,
    path = "/api/servers/{id}/plugins",
    params(("id" = String, Path, description = "server UUID")),
    request_body = ModEntry,
    responses(
        (status = 200, description = "Plugin staged for next apply", body = AddResponse),
        (status = 400, description = "Validation error or not a Paper server"),
        (status = 404, description = "Server not found")
    ),
    tag = "plugins"
)]
pub async fn add_pending(
    Path(id): Path<String>,
    State(state): State<AppState>,
    Json(entry): Json<ModEntry>,
) -> Result<Json<AddResponse>, AppError> {
    validate_mod_filename(&entry.filename)?;
    // download_url / sha512 are fetched verbatim by the sync Job's curl —
    // gate them against file:// / internal-Service SSRF and line injection.
    validate_download_url(&entry.download_url)?;
    validate_sha512_opt(entry.sha512.as_deref())?;

    // Optimistic-locking retry mirrors the mods path: read source_config,
    // stage the edit, conditional UPDATE keyed on the original raw JSON. A
    // concurrent writer that landed in between flips our rows-affected to 0;
    // re-read once and retry before surfacing a conflict.
    let (cfg_after, extra) = {
        let (mut cfg, raw_before) = load_paper_cfg_raw(&state, &id).await?;
        let extra = stage_add(&state, &mut cfg, &entry).await;
        let rows = save_paper_cfg_cas(&state, &id, &cfg, &raw_before).await?;
        if rows == 0 {
            let (mut cfg2, raw2) = load_paper_cfg_raw(&state, &id).await?;
            let extra2 = stage_add(&state, &mut cfg2, &entry).await;
            let rows2 = save_paper_cfg_cas(&state, &id, &cfg2, &raw2).await?;
            if rows2 == 0 {
                return Err(AppError::Conflict {
                    code: "source_config_conflict",
                    message: "concurrent plugin write; retry".to_owned(),
                });
            }
            (cfg2, extra2)
        } else {
            (cfg, extra)
        }
    };

    let added_count = 1 + extra.len();
    let now = Utc::now().timestamp();
    if let Err(e) = insert_audit(
        &state.pool,
        &id,
        "plugins_pending_add",
        Some(json!({
            "pending_count": cfg_after.pending_plugins.len(),
            "added_count": added_count,
        })),
        now,
    )
    .await
    {
        tracing::error!(error = ?e, "audit insert failed");
    }

    let mut added = Vec::with_capacity(added_count);
    added.push(entry);
    added.extend(extra);
    Ok(Json(AddResponse { added, added_count }))
}

async fn resolve_for_add(state: &AppState, cfg: &PaperConfig, seed: &ModEntry) -> Vec<ModEntry> {
    let installed: HashSet<(String, String)> = cfg
        .plugins
        .iter()
        .map(|p| (p.provider.clone(), p.project_id.clone()))
        .collect();
    let mut pending: HashSet<(String, String)> = cfg
        .pending_plugins
        .iter()
        .map(|p| (p.provider.clone(), p.project_id.clone()))
        .collect();
    pending.insert((seed.provider.clone(), seed.project_id.clone()));
    let known_aliases: HashSet<String> = cfg
        .plugins
        .iter()
        .chain(&cfg.pending_plugins)
        .chain(std::iter::once(seed))
        .flat_map(entry_aliases)
        .collect();

    let mut ctx = ResolveContext {
        mc_version: &cfg.mc_version,
        loader: "paper",
        installed,
        pending,
        known_aliases,
    };
    let http = ModpackHttp {
        cf: state.cf_client.as_deref(),
        mr: state.mr_client.as_ref(),
    };
    match resolve_required(seed, &mut ctx, &http).await {
        Ok(extra) => extra,
        Err(err) => {
            tracing::warn!(error = %err, "plugin dep resolver failed; proceeding without extras");
            Vec::new()
        }
    }
}

/// Stages an add into `cfg.pending_plugins`: seeds the draft from the live
/// list on the first edit since the last apply, resolves required deps from
/// upstream, then upserts the seed + deps by filename. Returns the extras.
/// Re-run as-is on a CAS retry.
async fn stage_add(state: &AppState, cfg: &mut PaperConfig, entry: &ModEntry) -> Vec<ModEntry> {
    if cfg.pending_plugins.is_empty() {
        cfg.pending_plugins.clone_from(&cfg.plugins);
    }
    let extra = resolve_for_add(state, cfg, entry).await;
    cfg.pending_plugins.retain(|p| p.filename != entry.filename);
    cfg.pending_plugins.push(entry.clone());
    for dep in &extra {
        cfg.pending_plugins.retain(|p| p.filename != dep.filename);
        cfg.pending_plugins.push(dep.clone());
    }
    extra
}

/// Stages a removal from `cfg.pending_plugins`: seeds the draft on the first
/// edit, drops the entry by filename, and collapses the draft back to empty
/// when it matches the live list ("no pending changes"). Re-run on retry.
fn stage_remove(cfg: &mut PaperConfig, filename: &str) {
    if cfg.pending_plugins.is_empty() {
        cfg.pending_plugins.clone_from(&cfg.plugins);
    }
    cfg.pending_plugins.retain(|p| p.filename != filename);
    if cfg.pending_plugins == cfg.plugins {
        cfg.pending_plugins = Vec::new();
    }
}

/// `DELETE /api/servers/{id}/plugins/{filename}` — stage removing a plugin.
///
/// Initialises `pending_plugins` from `plugins` if needed, then drops the
/// entry by filename. If the result is identical to `plugins`, resets
/// `pending_plugins` to empty so the UI shows "no pending changes".
///
/// # Errors
///
/// - 404 if the server doesn't exist.
/// - 400 `not_paper` if the server isn't a Paper source kind.
/// - 400 `mod_filename_invalid` if the filename fails validation.
#[utoipa::path(
    delete,
    path = "/api/servers/{id}/plugins/{filename}",
    params(
        ("id" = String, Path, description = "server UUID"),
        ("filename" = String, Path, description = "plugin filename to stage for removal")
    ),
    responses(
        (status = 204, description = "Plugin staged for removal"),
        (status = 400, description = "Validation error or not a Paper server"),
        (status = 404, description = "Server not found")
    ),
    tag = "plugins"
)]
pub async fn remove_pending(
    Path((id, filename)): Path<(String, String)>,
    State(state): State<AppState>,
) -> Result<StatusCode, AppError> {
    validate_mod_filename(&filename)?;

    // CAS retry mirrors the mods path so a concurrent edit can't silently
    // clobber this removal (lost update).
    let cfg_after = {
        let (mut cfg, raw_before) = load_paper_cfg_raw(&state, &id).await?;
        stage_remove(&mut cfg, &filename);
        let rows = save_paper_cfg_cas(&state, &id, &cfg, &raw_before).await?;
        if rows == 0 {
            let (mut cfg2, raw2) = load_paper_cfg_raw(&state, &id).await?;
            stage_remove(&mut cfg2, &filename);
            let rows2 = save_paper_cfg_cas(&state, &id, &cfg2, &raw2).await?;
            if rows2 == 0 {
                return Err(AppError::Conflict {
                    code: "source_config_conflict",
                    message: "concurrent plugin write; retry".to_owned(),
                });
            }
            cfg2
        } else {
            cfg
        }
    };

    let now = Utc::now().timestamp();
    if let Err(e) = insert_audit(
        &state.pool,
        &id,
        "plugins_pending_remove",
        Some(json!({"filename": filename, "pending_count": cfg_after.pending_plugins.len()})),
        now,
    )
    .await
    {
        tracing::error!(error = ?e, "audit insert failed");
    }
    Ok(StatusCode::NO_CONTENT)
}

/// Response body for `POST /api/servers/{id}/plugins/apply`.
#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct ApplyResponse {
    pub status: &'static str,
    pub server_id: String,
    pub pending_count: usize,
}

/// `POST /api/servers/{id}/plugins/apply` — kick the plugin-sync FSM.
///
/// # Errors
///
/// - 404 if the server doesn't exist.
/// - 400 `not_paper` if the server isn't a Paper source kind.
/// - 409 `nothing_pending` if `pending_plugins` is empty.
/// - 409 `apply_in_progress` if another update/apply is already running.
#[utoipa::path(
    post,
    path = "/api/servers/{id}/plugins/apply",
    params(("id" = String, Path, description = "server UUID")),
    responses(
        (status = 202, description = "Plugin-sync FSM started", body = ApplyResponse),
        (status = 400, description = "Not a Paper server"),
        (status = 404, description = "Server not found"),
        (status = 409, description = "Nothing pending or apply already in progress")
    ),
    tag = "plugins"
)]
pub async fn apply(
    Path(id): Path<String>,
    State(state): State<AppState>,
) -> Result<(StatusCode, Json<ApplyResponse>), AppError> {
    let cfg = load_paper_cfg(&state, &id).await?;
    if cfg.pending_plugins.is_empty() {
        return Err(AppError::Conflict {
            code: "nothing_pending",
            message: "no pending plugin changes to apply".to_owned(),
        });
    }
    let pending_count = cfg.pending_plugins.len();

    let Some(guard) = UpdateGuard::try_acquire(
        &id,
        state.update_locks.clone(),
        state.update_phase_buses.clone(),
        &state.update_errors,
    ) else {
        return Err(AppError::Conflict {
            code: "apply_in_progress",
            message: "an update or apply is already running for this server".to_owned(),
        });
    };

    let task_state = state.clone();
    let task_id = id.clone();
    tokio::spawn(async move {
        mods_apply::run(task_state, task_id, guard, SyncTarget::Plugins).await;
    });

    Ok((
        StatusCode::ACCEPTED,
        Json(ApplyResponse {
            status: "started",
            server_id: id,
            pending_count,
        }),
    ))
}

/// `GET /api/servers/{id}/plugins/apply/stream` — WS for the plugin-sync FSM.
///
/// Frame shape mirrors `mods/apply/stream` and `update/stream` so the
/// frontend reuses one phase viewer.
///
/// # Errors
///
/// - 404 if the server doesn't exist.
pub async fn apply_stream(
    Path(id): Path<String>,
    State(state): State<AppState>,
    upgrade: WebSocketUpgrade,
) -> Result<Response, AppError> {
    let _row = fetch_server_row(&state.pool, &id).await?;
    Ok(upgrade.on_upgrade(move |socket| run_ws(socket, state, id)))
}

async fn load_paper_cfg(state: &AppState, id: &str) -> Result<PaperConfig, AppError> {
    Ok(load_paper_cfg_raw(state, id).await?.0)
}

/// Loads the paper config alongside the raw `source_config` JSON, which the
/// mutating handlers use as the compare-and-swap key for
/// [`save_paper_cfg_cas`].
async fn load_paper_cfg_raw(state: &AppState, id: &str) -> Result<(PaperConfig, String), AppError> {
    let row: Option<(String, String)> =
        sqlx::query_as("SELECT source_kind, source_config FROM servers WHERE id = ?")
            .bind(id)
            .fetch_optional(&state.pool)
            .await?;
    let (kind, raw) = row.ok_or(AppError::NotFound)?;
    if kind != "paper" {
        return Err(AppError::BadRequest {
            code: "not_paper",
            message: "plugin endpoints only apply to paper servers".to_owned(),
        });
    }
    let cfg = serde_json::from_str(&raw)
        .map_err(|e| AppError::Internal(anyhow::anyhow!("source_config not paper JSON: {e}")))?;
    Ok((cfg, raw))
}

/// Compare-and-swap save: writes `cfg` only while `source_config` still
/// equals `raw_before`. Returns rows affected — 0 means a concurrent writer
/// landed first, so the caller re-reads and retries.
async fn save_paper_cfg_cas(
    state: &AppState,
    id: &str,
    cfg: &PaperConfig,
    raw_before: &str,
) -> Result<u64, AppError> {
    let raw = serde_json::to_string(cfg).map_err(|e| AppError::Internal(e.into()))?;
    let res =
        sqlx::query("UPDATE servers SET source_config = ? WHERE id = ? AND source_config = ?")
            .bind(&raw)
            .bind(id)
            .bind(raw_before)
            .execute(&state.pool)
            .await?;
    Ok(res.rows_affected())
}

#[derive(Debug, Serialize)]
#[serde(tag = "type", rename_all = "kebab-case")]
enum Frame {
    Hello { phase: UpdatePhase },
    Progress { phase: UpdatePhase },
    Done { result: DoneResult },
    End { reason: &'static str },
}

#[derive(Debug, Clone, Copy, Serialize)]
#[serde(rename_all = "kebab-case")]
enum DoneResult {
    Succeeded,
    Failed,
}

impl Frame {
    fn into_message(self) -> Message {
        let payload = serde_json::to_string(&self).expect("Frame serialization is infallible");
        Message::Text(Utf8Bytes::from(payload))
    }
}

fn terminal(p: UpdatePhase) -> Option<DoneResult> {
    match p {
        UpdatePhase::Succeeded => Some(DoneResult::Succeeded),
        UpdatePhase::Failed | UpdatePhase::RolledBack => Some(DoneResult::Failed),
        _ => None,
    }
}

async fn run_ws(socket: WebSocket, state: AppState, id: String) {
    let (sender, receiver) = socket.split();
    let (close_tx, close_rx) = oneshot::channel::<()>();
    let read_task = tokio::spawn(watch_close(receiver, close_tx));
    write_loop(sender, state, id, close_rx).await;
    read_task.abort();
}

async fn watch_close(mut rx: SplitStream<WebSocket>, close_tx: oneshot::Sender<()>) {
    while let Some(msg) = rx.next().await {
        match msg {
            Ok(Message::Close(_)) | Err(_) => break,
            _ => {}
        }
    }
    let _ = close_tx.send(());
}

async fn write_loop(
    mut sender: SplitSink<WebSocket, Message>,
    state: AppState,
    id: String,
    mut close_rx: oneshot::Receiver<()>,
) {
    let rx_opt: Option<watch::Receiver<UpdatePhase>> = state
        .update_phase_buses
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(&id)
        .cloned();

    let Some(mut rx) = rx_opt else {
        // Same race-window guard as mods/apply: a fast plugin sync that
        // finished before the WS connected still has its terminal phase
        // in `update_terminals` for ~30 s.
        if let Some(phase) = recent_terminal(&state, &id) {
            let _ = sender.send(Frame::Hello { phase }.into_message()).await;
            if let Some(result) = terminal(phase) {
                let _ = sender.send(Frame::Done { result }.into_message()).await;
            }
            let _ = sender
                .send(Message::Close(Some(CloseFrame {
                    code: 1000,
                    reason: Utf8Bytes::from(""),
                })))
                .await;
            return;
        }
        let _ = sender
            .send(
                Frame::Hello {
                    phase: UpdatePhase::Queued,
                }
                .into_message(),
            )
            .await;
        let _ = sender
            .send(
                Frame::End {
                    reason: "no-apply-in-progress",
                }
                .into_message(),
            )
            .await;
        let _ = sender
            .send(Message::Close(Some(CloseFrame {
                code: 1000,
                reason: Utf8Bytes::from(""),
            })))
            .await;
        return;
    };

    let current = *rx.borrow_and_update();
    if sender
        .send(Frame::Hello { phase: current }.into_message())
        .await
        .is_err()
    {
        return;
    }
    if let Some(result) = terminal(current) {
        let _ = sender.send(Frame::Done { result }.into_message()).await;
        return;
    }

    let mut hb = interval(HEARTBEAT);
    hb.set_missed_tick_behavior(MissedTickBehavior::Skip);
    hb.tick().await;

    loop {
        tokio::select! {
            biased;
            _ = &mut close_rx => return,
            _ = hb.tick() => {
                if sender.send(Message::Ping(Bytes::new())).await.is_err() {
                    return;
                }
            }
            changed = rx.changed() => {
                if changed.is_err() {
                    let _ = sender.send(Frame::Done { result: DoneResult::Failed }.into_message()).await;
                    return;
                }
                let phase = *rx.borrow_and_update();
                if sender.send(Frame::Progress { phase }.into_message()).await.is_err() {
                    return;
                }
                if let Some(result) = terminal(phase) {
                    let _ = sender.send(Frame::Done { result }.into_message()).await;
                    return;
                }
            }
        }
    }
}
