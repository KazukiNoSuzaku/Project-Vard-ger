//! The six tool handlers. Each returns an MCP `CallToolResult`; failures the agent
//! should react to (the human took over, declined, stopped) are results with
//! `isError: true` and a machine-readable `error` code, never JSON-RPC errors.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use base64::Engine as _;
use serde_json::{Map, Value, json};
use vardoger_core::{Action, DaemonState, DisplayId, Rect, RiskLevel, classify_risk};
use vardoger_daemon::{Daemon, DaemonError, Reason};
use vardoger_encode::{EncodeError, EncodeOptions, JpegEncoder};
use vardoger_platform::{Annotation, AnnotationStyle, DisplayInfo};

use crate::coords::{View, map_points};
use crate::schema;

/// Settings for [`Tools`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ToolsConfig {
    /// Screenshot size and quality.
    pub encode: EncodeOptions,
    /// How long annotations stay when the caller gives no `ttl_ms`.
    pub default_annotation_ttl: Duration,
    /// Most windows listed by `desktop_observe`.
    pub max_windows: usize,
}

impl Default for ToolsConfig {
    fn default() -> Self {
        Self {
            encode: EncodeOptions::default(),
            default_annotation_ttl: Duration::from_secs(4),
            max_windows: 20,
        }
    }
}

const MAX_TTL_MS: u64 = 60_000;
const MAX_BOXES: usize = 32;
const MAX_LABEL_CHARS: usize = 80;

/// A tool failure the agent should read: a stable code plus guidance.
#[derive(Debug)]
struct ToolError {
    code: &'static str,
    message: String,
}

fn err(code: &'static str, message: impl Into<String>) -> ToolError {
    ToolError {
        code,
        message: message.into(),
    }
}

fn invalid(message: impl Into<String>) -> ToolError {
    err("invalid_arguments", message)
}

type ToolResult = Result<(Value, Vec<Value>), ToolError>;

#[derive(Debug, Default)]
struct Views {
    by_display: HashMap<DisplayId, View>,
    last: Option<DisplayId>,
}

/// The tool implementations, sharing one [`Daemon`].
#[derive(Debug)]
pub struct Tools {
    daemon: Arc<Daemon>,
    config: ToolsConfig,
    encoder: Mutex<JpegEncoder>,
    views: Mutex<Views>,
    /// Bumped by every annotation change, so an expiring batch never clears a newer one.
    annotation_gen: Arc<AtomicU64>,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

fn reason_str(r: &Reason) -> &'static str {
    match r {
        Reason::SessionStarted => "session_started",
        Reason::PhysicalPointer { .. } => "user_moved_mouse",
        Reason::PhysicalKey { .. } => "user_pressed_key",
        Reason::PhysicalButton { .. } => "user_clicked",
        Reason::PhysicalScroll => "user_scrolled",
        Reason::DoubleEscape => "user_double_escape",
        Reason::Resumed => "resumed",
        Reason::StopRequested => "stop_requested",
        Reason::StopClicked => "user_clicked_stop",
        Reason::ConfirmRequested { .. } => "confirm_requested",
        Reason::ConfirmApproved { .. } => "user_confirmed",
        Reason::ConfirmCancelled { .. } => "user_cancelled_confirm",
        Reason::ConfirmTimedOut { .. } => "confirm_timed_out",
        Reason::ConfirmUnavailable { .. } => "confirm_unavailable",
    }
}

fn object(args: &Value, allowed: &[&str]) -> Result<Map<String, Value>, ToolError> {
    let map = match args {
        Value::Null => Map::new(),
        Value::Object(m) => m.clone(),
        _ => return Err(invalid("arguments must be an object")),
    };
    if let Some(k) = map.keys().find(|k| !allowed.contains(&k.as_str())) {
        return Err(invalid(format!(
            "unknown argument `{k}`; expected one of {allowed:?}"
        )));
    }
    Ok(map)
}

fn display_arg(args: &Map<String, Value>) -> Result<Option<DisplayId>, ToolError> {
    match args.get("display") {
        None | Some(Value::Null) => Ok(None),
        Some(v) => v
            .as_u64()
            .and_then(|n| u32::try_from(n).ok())
            .map(|n| Some(DisplayId(n)))
            .ok_or_else(|| invalid("display must be a non-negative integer")),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Coords {
    Screenshot,
    Logical,
}

fn coords_arg(args: &Map<String, Value>) -> Result<Coords, ToolError> {
    match args.get("coords").and_then(Value::as_str) {
        None | Some("screenshot") => Ok(Coords::Screenshot),
        Some("logical") => Ok(Coords::Logical),
        Some(other) => Err(invalid(format!(
            "coords must be \"screenshot\" or \"logical\", not {other:?}"
        ))),
    }
}

fn rect_json(r: Rect) -> Value {
    json!({ "x": r.origin.x, "y": r.origin.y, "width": r.width, "height": r.height })
}

fn intersects(a: Rect, b: Rect) -> bool {
    let end = |o: i32, len: u32| i64::from(o) + i64::from(len);
    i64::from(a.origin.x) < end(b.origin.x, b.width)
        && i64::from(b.origin.x) < end(a.origin.x, a.width)
        && i64::from(a.origin.y) < end(b.origin.y, b.height)
        && i64::from(b.origin.y) < end(a.origin.y, a.height)
}

impl Tools {
    /// # Errors
    /// An invalid [`EncodeOptions`].
    pub fn new(daemon: Arc<Daemon>, config: ToolsConfig) -> Result<Self, EncodeError> {
        Ok(Self {
            encoder: Mutex::new(JpegEncoder::new(config.encode)?),
            daemon,
            config,
            views: Mutex::default(),
            annotation_gen: Arc::new(AtomicU64::new(0)),
        })
    }

    pub fn daemon(&self) -> &Arc<Daemon> {
        &self.daemon
    }

    /// Run tool `name`. `None` if there is no such tool.
    pub fn call(&self, name: &str, args: &Value) -> Option<Value> {
        let outcome = match name {
            schema::OBSERVE => self.observe(args),
            schema::ACT => self.act(args),
            schema::ANNOTATE => self.annotate(args),
            schema::STATUS => self.status(args),
            schema::RESUME => self.resume(args),
            schema::STOP => self.stop(args),
            _ => return None,
        };
        Some(match outcome {
            Ok((data, mut content)) => {
                content.push(json!({ "type": "text", "text": data.to_string() }));
                json!({ "content": content, "structuredContent": data, "isError": false })
            }
            Err(e) => {
                tracing::info!(tool = name, code = e.code, message = %e.message, "tool error");
                let data = json!({
                    "error": e.code,
                    "message": e.message,
                    "session": self.session_json(),
                });
                json!({
                    "content": [{ "type": "text", "text": data.to_string() }],
                    "structuredContent": data,
                    "isError": true,
                })
            }
        })
    }

    /// End the session when the client disconnects.
    pub fn shutdown(&self) {
        self.clear_annotations();
        self.daemon.stop();
    }

    // ---- session ----

    fn stopped_by_human(&self) -> bool {
        self.daemon.state() == DaemonState::Stopped
            && self
                .daemon
                .last_transition()
                .is_some_and(|t| t.reason.is_human())
    }

    fn session_json(&self) -> Value {
        let state = self.daemon.state();
        let last = self.daemon.last_transition();
        let guidance = match state {
            DaemonState::Idle => "No session yet; desktop_act starts one.",
            DaemonState::Running => "Ready for actions.",
            DaemonState::PausedByHuman => {
                "The user took control of the mouse or keyboard. Stop acting and tell the user; call session_resume only when they ask you to continue."
            }
            DaemonState::AwaitingConfirm => {
                "A confirm card is on screen, waiting for the user to click Confirm or Cancel."
            }
            DaemonState::Stopped if self.stopped_by_human() => {
                "The user stopped the session. Do not continue. It cannot be resumed from here; the user can restart it by reconnecting the vardoger MCP server."
            }
            DaemonState::Stopped => "Session stopped. session_resume starts a new one.",
        };
        json!({
            "state": state,
            "last_change": last.as_ref().map(|t| json!({
                "reason": reason_str(&t.reason),
                "by_user": t.reason.is_human(),
                "from": t.from,
            })),
            "pending_confirm": self.daemon.pending_confirm().map(|id| id.0),
            "hud_available": self.daemon.hud_available(),
            "guidance": guidance,
        })
    }

    /// Map a state that blocks acting to the error the agent should see.
    fn blocked(&self, state: DaemonState) -> ToolError {
        match state {
            DaemonState::PausedByHuman => err(
                "paused_by_human",
                "The user took over the mouse or keyboard, so vardoger paused and released every held key. Do not retry. Tell the user and wait; call session_resume only when they ask you to continue.",
            ),
            DaemonState::AwaitingConfirm => err(
                "awaiting_confirm",
                "Another action is waiting for the user to confirm it on screen.",
            ),
            DaemonState::Stopped if self.stopped_by_human() => err(
                "stopped_by_user",
                "The user stopped the session (double-Escape or the Stop button). Do not continue.",
            ),
            DaemonState::Stopped => err(
                "session_stopped",
                "The session is stopped; call session_resume to start a new one.",
            ),
            DaemonState::Idle | DaemonState::Running => {
                err("invalid_state", format!("cannot act while {state}"))
            }
        }
    }

    fn status(&self, args: &Value) -> ToolResult {
        object(args, &[])?;
        self.daemon.process_pending();
        Ok((self.session_json(), Vec::new()))
    }

    fn resume(&self, args: &Value) -> ToolResult {
        object(args, &[])?;
        self.daemon.process_pending();
        let state = self.daemon.state();
        let result = match state {
            DaemonState::Running => Ok(state),
            DaemonState::PausedByHuman => self.daemon.resume(),
            DaemonState::Idle => self.daemon.start(),
            DaemonState::Stopped if !self.stopped_by_human() => self.daemon.start(),
            DaemonState::Stopped | DaemonState::AwaitingConfirm => return Err(self.blocked(state)),
        };
        result.map_err(|e| self.daemon_error(&e))?;
        tracing::info!(from = %state, "session resumed");
        Ok((self.session_json(), Vec::new()))
    }

    fn stop(&self, args: &Value) -> ToolResult {
        object(args, &[])?;
        self.clear_annotations();
        self.daemon.stop();
        Ok((self.session_json(), Vec::new()))
    }

    // ---- observe ----

    fn pick_display(&self, wanted: Option<DisplayId>) -> Result<DisplayInfo, ToolError> {
        let displays = self.daemon.displays().map_err(|e| self.daemon_error(&e))?;
        let wanted = wanted.or(lock(&self.views).last);
        let found = match wanted {
            Some(id) => displays.iter().find(|d| d.id == id),
            None => displays
                .iter()
                .find(|d| d.is_primary)
                .or_else(|| displays.first()),
        };
        found.cloned().ok_or_else(|| {
            let ids: Vec<u32> = displays.iter().map(|d| d.id.0).collect();
            invalid(format!("no such display; connected displays: {ids:?}"))
        })
    }

    fn observe(&self, args: &Value) -> ToolResult {
        let args = object(args, &["display", "include_windows"])?;
        let include_windows = args
            .get("include_windows")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        self.daemon.process_pending();
        let info = self.pick_display(display_arg(&args)?)?;
        let frame = self
            .daemon
            .capture(info.id)
            .map_err(|e| self.daemon_error(&e))?;
        let jpeg = lock(&self.encoder)
            .encode(&frame)
            .map_err(|e| err("encode_failed", e.to_string()))?;
        let view = View {
            display: info.id,
            bounds: info.bounds,
            image_width: jpeg.width,
            image_height: jpeg.height,
        };
        {
            let mut views = lock(&self.views);
            views.by_display.insert(info.id, view);
            views.last = Some(info.id);
        }

        let mut data = json!({
            "display": {
                "id": info.id.0,
                "name": info.name,
                "bounds_logical": rect_json(info.bounds),
                "scale_factor": info.scale_factor,
            },
            "image": { "width": jpeg.width, "height": jpeg.height },
            "coords": "Pass screenshot pixel coordinates of this image to desktop_act and overlay_annotate.",
            "session": self.session_json(),
        });
        if include_windows {
            match self.daemon.windows() {
                Ok(windows) => {
                    let list: Vec<Value> = windows
                        .iter()
                        .filter(|w| w.focused || intersects(w.bounds, info.bounds))
                        .take(self.config.max_windows)
                        .map(|w| {
                            json!({
                                "id": w.id.0,
                                "app": w.app,
                                "title": w.title,
                                "bounds": rect_json(view.rect_to_image(w.bounds)),
                                "focused": w.focused,
                            })
                        })
                        .collect();
                    let active = list.iter().find(|w| w["focused"] == json!(true)).cloned();
                    data["active_window"] = active.unwrap_or(Value::Null);
                    data["windows"] = Value::Array(list);
                }
                Err(e) => data["windows_error"] = json!(e.to_string()),
            }
        }
        let image = json!({
            "type": "image",
            "data": base64::engine::general_purpose::STANDARD.encode(&jpeg.bytes),
            "mimeType": "image/jpeg",
        });
        Ok((data, vec![image]))
    }

    // ---- act ----

    fn view_for(&self, display: Option<DisplayId>) -> Result<View, ToolError> {
        let views = lock(&self.views);
        let id = display.or(views.last).ok_or_else(|| {
            err("observe_first", "Screenshot coordinates need an image: call desktop_observe first (or pass coords=\"logical\").")
        })?;
        views.by_display.get(&id).copied().ok_or_else(|| {
            err(
                "observe_first",
                format!(
                    "display {} has not been observed yet: call desktop_observe with display={}",
                    id.0, id.0
                ),
            )
        })
    }

    fn act(&self, args: &Value) -> ToolResult {
        let args = object(args, &["action", "risk", "coords", "display"])?;
        let action: Action =
            serde_json::from_value(args.get("action").cloned().unwrap_or(Value::Null))
                .map_err(|e| invalid(format!("action: {e}")))?;
        let risk: RiskLevel = match args.get("risk") {
            None => {
                return Err(invalid(
                    "risk is required: \"safe\" or \"confirm_required\"",
                ));
            }
            Some(v) => serde_json::from_value(v.clone())
                .map_err(|_| invalid("risk must be \"safe\" or \"confirm_required\""))?,
        };
        let targets_a_point = !matches!(
            action,
            Action::Type { .. } | Action::KeyCombo { .. } | Action::FocusWindow { .. }
        );
        let action = match coords_arg(&args)? {
            Coords::Logical => action,
            Coords::Screenshot if !targets_a_point => action,
            Coords::Screenshot => {
                let view = self.view_for(display_arg(&args)?)?;
                map_points(action, |p| view.to_logical(p)).map_err(invalid)?
            }
        };
        action
            .validate()
            .map_err(|e| err("invalid_action", e.to_string()))?;

        self.daemon.process_pending();
        match self.daemon.state() {
            DaemonState::Running => {}
            DaemonState::Idle => {
                self.daemon.start().map_err(|e| self.daemon_error(&e))?;
            }
            state => return Err(self.blocked(state)),
        }

        let gated = risk.escalate(classify_risk(&action)).requires_confirm();
        tracing::info!(kind = action.kind(), %risk, gated, "act");
        self.daemon
            .execute(&action, risk)
            .map_err(|e| self.daemon_error(&e))?;
        let mut data = json!({
            "done": true,
            "action": action.kind(),
            "session": self.session_json(),
        });
        if gated {
            data["confirmed_by_user"] = json!(true);
        }
        if risk == RiskLevel::Safe && gated {
            data["note"] = json!(
                "vardoger judged this action destructive and required the user's confirmation."
            );
        }
        Ok((data, Vec::new()))
    }

    fn daemon_error(&self, e: &DaemonError) -> ToolError {
        match e {
            DaemonError::Interrupted { state } | DaemonError::InvalidState { state, .. } => {
                let mut te = self.blocked(*state);
                if matches!(e, DaemonError::Interrupted { .. }) {
                    te.message = format!("The action was interrupted part-way. {}", te.message);
                }
                te
            }
            DaemonError::ConfirmDenied { .. } => err(
                "declined_by_user",
                "The user declined this action on the confirm card; nothing was done. Do not retry it unless the user asks.",
            ),
            DaemonError::ConfirmTimedOut { .. } => err(
                "confirm_timed_out",
                "Nobody confirmed the action in time; nothing was done. Ask the user before trying again.",
            ),
            DaemonError::ConfirmUnavailable => err("confirm_unavailable", e.to_string()),
            DaemonError::Invalid(a) => err("invalid_action", a.to_string()),
            DaemonError::Platform(p) => err("platform_error", p.to_string()),
        }
    }

    // ---- annotate ----

    fn clear_annotations(&self) {
        self.annotation_gen.fetch_add(1, Ordering::AcqRel);
        let _ = self.daemon.annotate(&[]);
    }

    fn parse_box(b: &Value, view: Option<&View>) -> Result<Annotation, ToolError> {
        let obj = object(b, &["x", "y", "width", "height", "label", "style"])?;
        let int = |k: &str| {
            obj.get(k)
                .and_then(Value::as_i64)
                .and_then(|v| i32::try_from(v).ok())
                .ok_or_else(|| invalid(format!("box.{k} must be an integer")))
        };
        let size = |k: &str| {
            int(k).and_then(|v| {
                u32::try_from(v)
                    .ok()
                    .filter(|v| *v > 0)
                    .ok_or_else(|| invalid(format!("box.{k} must be positive")))
            })
        };
        let rect = Rect::new(int("x")?, int("y")?, size("width")?, size("height")?);
        let rect = match view {
            Some(v) => v.rect_to_logical(rect).map_err(invalid)?,
            None => rect,
        };
        let label = match obj.get("label") {
            None | Some(Value::Null) => None,
            Some(Value::String(s)) => Some(s.chars().take(MAX_LABEL_CHARS).collect()),
            Some(_) => return Err(invalid("box.label must be a string")),
        };
        let style = match obj.get("style").and_then(Value::as_str) {
            None | Some("box") => AnnotationStyle::Box,
            Some("target") => AnnotationStyle::Target,
            Some(s) => {
                return Err(invalid(format!(
                    "box.style must be \"box\" or \"target\", not {s:?}"
                )));
            }
        };
        Ok(Annotation { rect, label, style })
    }

    fn annotate(&self, args: &Value) -> ToolResult {
        let args = object(args, &["boxes", "ttl_ms", "coords", "display"])?;
        let boxes = args
            .get("boxes")
            .and_then(Value::as_array)
            .ok_or_else(|| invalid("boxes must be an array (empty clears the overlay)"))?;
        if boxes.len() > MAX_BOXES {
            return Err(invalid(format!("at most {MAX_BOXES} boxes")));
        }
        let ttl = match args.get("ttl_ms") {
            None | Some(Value::Null) => self.config.default_annotation_ttl,
            Some(v) => Duration::from_millis(
                v.as_u64()
                    .filter(|ms| *ms <= MAX_TTL_MS)
                    .ok_or_else(|| invalid(format!("ttl_ms must be 0..={MAX_TTL_MS}")))?,
            ),
        };
        let view = match coords_arg(&args)? {
            Coords::Logical => None,
            Coords::Screenshot if boxes.is_empty() => None,
            Coords::Screenshot => Some(self.view_for(display_arg(&args)?)?),
        };
        let annotations = boxes
            .iter()
            .map(|b| Self::parse_box(b, view.as_ref()))
            .collect::<Result<Vec<_>, _>>()?;

        let generation = self.annotation_gen.fetch_add(1, Ordering::AcqRel) + 1;
        self.daemon.annotate(&annotations).map_err(|e| {
            err(
                "hud_unavailable",
                format!("the overlay could not draw: {e}"),
            )
        })?;
        if !annotations.is_empty() && !ttl.is_zero() {
            let daemon = Arc::downgrade(&self.daemon);
            let current = Arc::clone(&self.annotation_gen);
            let _ = std::thread::Builder::new()
                .name("vardoger-annotation-ttl".into())
                .spawn(move || {
                    std::thread::sleep(ttl);
                    if current.load(Ordering::Acquire) == generation
                        && let Some(d) = daemon.upgrade()
                    {
                        let _ = d.annotate(&[]);
                    }
                });
        }
        let ttl_ms = u64::try_from(ttl.as_millis()).unwrap_or(u64::MAX);
        Ok((
            json!({ "shown": annotations.len(), "ttl_ms": ttl_ms }),
            Vec::new(),
        ))
    }
}
