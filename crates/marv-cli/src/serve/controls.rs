//! What a client can do to a session besides talking to it, as the person at the terminal can: `/mode`, `/model` and
//! `/think` ([`settings`]), `/compact`, `/undo` and `/usage`.
//!
//! Deliberately not here: yolo, the sandbox and `approveSandboxed`. Those decide what runs without asking, and they
//! come from the person's own config; nothing over the API widens them (docs/SECURITY.md, guard
//! `serve.rs::no_setting_over_the_api_widens_what_runs_unasked`).

use std::sync::Arc;

use hyper::{Response, StatusCode};
use marv_core::printable;
use marv_session::session::{Configure, ProviderChoice, SessionError, SessionMode};
use serde::Deserialize;
use serde_json::{Value, json};

use super::{Body, Served, error, full, info};

const WORKING: &str = "A turn is running: wait for its result, or interrupt it.";

/// `POST /sessions/{id}/settings`: only what's named changes, from the next turn, for this session (nothing is saved).
/// An unknown name is refused, so a client asking for more than there is hears so.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Settings {
    /// `"default"` or `"plan"` (#303).
    mode: Option<String>,
    /// Another model of the configured provider.
    model: Option<String>,
    thinking: Option<bool>,
}

pub fn settings(served: &Served, asked: Settings) -> Response<Body> {
    let mode = match asked.mode.as_deref().map(|m| SessionMode::parse(m).ok_or(m)) {
        Some(Err(name)) => return super::no_mode(name),
        Some(Ok(mode)) => Some(mode),
        None => None,
    };
    let model = asked.model.map(|m| m.trim().to_string());
    let provider = match model {
        Some(model) if model.is_empty() => return error(StatusCode::BAD_REQUEST, "\"model\" is empty."),
        // As `marv -p -m`: the config's provider with this model.
        Some(model) => match crate::session_setup::load(&[("MARV_MODEL", Some(&model))])
            .and_then(|loaded| crate::headless::provider_option(&loaded.config))
        {
            Ok(option) => Some(ProviderChoice::Option(option)),
            Err(e) => return error(StatusCode::BAD_REQUEST, &e),
        },
        None => None,
    };
    if let Err(e) = served.session.configure(Configure { mode, provider, thinking: asked.thinking, ..Configure::default() }) {
        return error(StatusCode::BAD_REQUEST, &e.to_string());
    }
    let now = info(served);
    // Every client sees it, whichever one changed it.
    served.live.publish(json!({
        "type": "settings", "mode": now["mode"], "provider": now["provider"], "model": now["model"], "thinking": now["thinking"],
    }));
    full(StatusCode::OK, now)
}

/// `POST /sessions/{id}/compact`: starts it (202). Its end is the `compaction` event, as for one Marv started itself;
/// an interrupt stops it.
pub fn compact(served: &Arc<Served>, focus: Option<String>) -> Response<Body> {
    if served.session.busy() {
        return error(StatusCode::CONFLICT, WORKING);
    }
    let served = served.clone();
    tokio::spawn(async move {
        served.live.publish(json!({"type": "status", "status": "compacting"}));
        let focus = focus.as_deref().map(str::trim).filter(|f| !f.is_empty());
        served.live.publish(match served.session.compact(focus).await {
            Ok(result) => marv_session::compaction_json(&result),
            // A turn got in first.
            Err(e) => json!({"type": "compaction", "compacted": false, "reason": "failed", "error": e.to_string()}),
        });
    });
    full(StatusCode::ACCEPTED, json!({"accepted": true}))
}

/// `GET /sessions/{id}/undo`: what undoing the last turn would do to each file, and an id that `POST` takes. The plan
/// is kept, so what's applied is what was shown.
pub async fn undo_plan(served: &Served) -> Response<Body> {
    let nothing = |why: String| full(StatusCode::OK, json!({"id": null, "reason": why}));
    let plan = match served.session.undo_plan().await {
        Ok(Ok(plan)) if plan.files.is_empty() => {
            return nothing(format!("turn {} changed nothing in this project's folder", plan.turn));
        }
        Ok(Ok(plan)) => plan,
        Ok(Err(refusal)) => return nothing(refusal.reason),
        Err(e) => return refused(&e),
    };
    let id = served.live.new_id("u");
    let files: Vec<Value> = plan
        .files
        .iter()
        .map(|f| {
            json!({
                "path": f.path, "action": f.action.as_str(), "changed_since": f.changed_since, "binary": f.binary, "diff": f.diff,
            })
        })
        .collect();
    let shown = json!({"id": id, "turn": plan.turn, "label": plan.label, "files": files, "not_restored": plan.not_restored});
    *served.undo.lock().unwrap_or_else(|e| e.into_inner()) = Some((id, plan));
    full(StatusCode::OK, shown)
}

/// `POST /sessions/{id}/undo`: applies the plan with this id, once. A client may answer long after it was shown, with a
/// file edited meanwhile: planned again, and applied only if that comes out the same.
pub async fn undo(served: &Served, id: &str) -> Response<Body> {
    let plan = {
        let mut kept = served.undo.lock().unwrap_or_else(|e| e.into_inner());
        match kept.take() {
            Some((shown, plan)) if shown == id => plan,
            other => {
                *kept = other;
                return error(StatusCode::CONFLICT, "That isn't the undo shown last: GET it again, then send its id.");
            }
        }
    };
    match served.session.undo_plan().await {
        Ok(Ok(now)) if now.head == plan.head && now.files == plan.files => {}
        Ok(_) => {
            return error(StatusCode::CONFLICT, "The files changed since this undo was shown: GET it again, then send its id.");
        }
        Err(e) => return refused(&e),
    }
    let result = match served.session.undo(&plan).await {
        Ok(result) => result,
        Err(e) => return refused(&e),
    };
    let text = marv_session::undo_summary(&plan, &result);
    served.live.publish(json!({"type": "notice", "text": text}));
    let left: Vec<Value> = result.refused.iter().map(|r| json!({"path": r.path, "reason": r.reason})).collect();
    full(
        StatusCode::OK,
        json!({
            "text": text, "restored": result.restored, "recreated": result.recreated, "deleted": result.deleted, "refused": left,
        }),
    )
}

/// `GET /sessions/{id}/usage`: the last request's tokens, the session's totals, and what fills the context.
pub fn usage(served: &Served) -> Response<Body> {
    let usage = served.session.usage();
    full(
        StatusCode::OK,
        json!({
            "last": usage.last,
            "totals": usage.totals,
            "context_length": usage.context_length,
            "context": served.session.context_breakdown(),
        }),
    )
}

fn refused(e: &SessionError) -> Response<Body> {
    match e {
        SessionError::Busy => error(StatusCode::CONFLICT, WORKING),
        // The files or the checkpoints moved on since it was shown.
        SessionError::Undo(_) => error(StatusCode::CONFLICT, &printable(&e.to_string())),
        _ => error(StatusCode::BAD_REQUEST, &printable(&e.to_string())),
    }
}
