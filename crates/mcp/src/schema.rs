//! Tool definitions advertised by `tools/list`.

use serde_json::{Value, json};

pub const OBSERVE: &str = "desktop_observe";
pub const ACT: &str = "desktop_act";
pub const ANNOTATE: &str = "overlay_annotate";
pub const STATUS: &str = "session_status";
pub const RESUME: &str = "session_resume";
pub const STOP: &str = "session_stop";

fn point() -> Value {
    json!({
        "type": "object",
        "properties": { "x": { "type": "integer" }, "y": { "type": "integer" } },
        "required": ["x", "y"],
        "additionalProperties": false
    })
}

fn modifiers() -> Value {
    json!({
        "type": "array",
        "items": { "type": "string", "enum": ["shift", "ctrl", "alt", "cmd"] },
        "description": "Modifiers held during the action (cmd = Command/Windows key)."
    })
}

fn button() -> Value {
    json!({ "type": "string", "enum": ["left", "right", "middle"], "default": "left" })
}

fn variant(name: &str, description: &str, props: &Value, required: &[&str]) -> Value {
    let mut properties = json!({ "action": { "const": name } });
    if let (Some(dst), Some(src)) = (properties.as_object_mut(), props.as_object()) {
        dst.extend(src.clone());
    }
    let mut req = vec!["action"];
    req.extend_from_slice(required);
    json!({
        "type": "object",
        "description": description,
        "properties": properties,
        "required": req,
        "additionalProperties": false
    })
}

fn action_schema() -> Value {
    let p = point();
    json!({
        "oneOf": [
            variant("click", "Click at a point.",
                &json!({ "at": p, "button": button(), "modifiers": modifiers() }), &["at"]),
            variant("double_click", "Double-click at a point.",
                &json!({ "at": p, "button": button(), "modifiers": modifiers() }), &["at"]),
            variant("move", "Move the pointer (hover). duration_ms > 0 glides there.",
                &json!({ "to": p, "modifiers": modifiers(),
                         "duration_ms": { "type": "integer", "minimum": 0, "maximum": 10000 } }),
                &["to"]),
            variant("type", "Type text into the focused element (max 4096 characters; newlines and tabs allowed).",
                &json!({ "text": { "type": "string", "minLength": 1, "maxLength": 4096 } }), &["text"]),
            variant("key_combo", "Press a key or chord, e.g. \"enter\", \"cmd+s\", \"ctrl+shift+t\", \"f5\".",
                &json!({ "combo": { "type": "string" } }), &["combo"]),
            variant("scroll", "Scroll at a point, in wheel lines. Positive dy scrolls content down, positive dx right.",
                &json!({ "at": p, "dx": { "type": "integer" }, "dy": { "type": "integer" },
                         "modifiers": modifiers() }), &["at"]),
            variant("focus_window", "Raise and focus a window by the id desktop_observe listed.",
                &json!({ "window": { "type": "integer", "minimum": 0 } }), &["window"]),
        ]
    })
}

fn coords() -> Value {
    json!({
        "type": "string",
        "enum": ["screenshot", "logical"],
        "default": "screenshot",
        "description": "screenshot: pixels of the latest desktop_observe image of that display. logical: desktop points."
    })
}

fn display() -> Value {
    json!({
        "type": "integer",
        "minimum": 0,
        "description": "Display id. Defaults to the most recently observed display (or the primary one)."
    })
}

fn empty() -> Value {
    json!({ "type": "object", "properties": {}, "additionalProperties": false })
}

pub fn tool_list() -> Value {
    json!([
        {
            "name": OBSERVE,
            "title": "Observe the desktop",
            "description": "Take a screenshot of a display (vardoger's own overlay is never in it) and list the on-screen windows, with the focused window marked. Window bounds are in the screenshot's pixel coordinates. Call this before acting and after each action to check the result.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "display": display(),
                    "include_windows": { "type": "boolean", "default": true }
                },
                "additionalProperties": false
            },
            "annotations": { "readOnlyHint": true, "openWorldHint": false }
        },
        {
            "name": ACT,
            "title": "Act on the desktop",
            "description": "Perform one mouse or keyboard action through vardoger's safety daemon. You must classify every action: risk=\"safe\" for navigation and reversible input; risk=\"confirm_required\" for anything that sends, submits, publishes, deletes, purchases, changes settings, or is hard to undo. Confirm-required actions (and anything vardoger flags as destructive, e.g. typing `rm -rf`) wait until the human clicks Confirm on the screen; you cannot approve them, and they may be declined. If the human touches the mouse or keyboard, the action is interrupted and the session pauses: stop, tell the user, and wait for them before calling session_resume.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "action": action_schema(),
                    "risk": { "type": "string", "enum": ["safe", "confirm_required"] },
                    "coords": coords(),
                    "display": display()
                },
                "required": ["action", "risk"],
                "additionalProperties": false
            },
            "annotations": { "destructiveHint": true, "openWorldHint": true }
        },
        {
            "name": ANNOTATE,
            "title": "Annotate the overlay",
            "description": "Draw temporary boxes with labels on vardoger's on-screen overlay, e.g. to show the user what you are about to click. They are visible to the human but never appear in screenshots. An empty list clears them.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "boxes": {
                        "type": "array",
                        "maxItems": 32,
                        "items": {
                            "type": "object",
                            "properties": {
                                "x": { "type": "integer" }, "y": { "type": "integer" },
                                "width": { "type": "integer", "minimum": 1 },
                                "height": { "type": "integer", "minimum": 1 },
                                "label": { "type": "string", "maxLength": 80 },
                                "style": { "type": "string", "enum": ["box", "target"], "default": "box" }
                            },
                            "required": ["x", "y", "width", "height"],
                            "additionalProperties": false
                        }
                    },
                    "ttl_ms": { "type": "integer", "minimum": 0, "maximum": 60000, "default": 4000,
                                "description": "How long they stay; 0 keeps them until replaced." },
                    "coords": coords(),
                    "display": display()
                },
                "required": ["boxes"],
                "additionalProperties": false
            },
            "annotations": { "readOnlyHint": true, "openWorldHint": false }
        },
        {
            "name": STATUS,
            "title": "Session status",
            "description": "Report the safety session state (idle, running, paused_by_human, awaiting_confirm, stopped), why it last changed, and whether a confirm card is waiting for the human.",
            "inputSchema": empty(),
            "annotations": { "readOnlyHint": true, "openWorldHint": false }
        },
        {
            "name": RESUME,
            "title": "Resume the session",
            "description": "Resume after the human took over (paused_by_human), or start a new session after session_stop. Only call this when the user has told you to continue. A session the user stopped themselves (double-Escape or the overlay's Stop button) cannot be resumed from here.",
            "inputSchema": empty(),
            "annotations": { "openWorldHint": false }
        },
        {
            "name": STOP,
            "title": "Stop the session",
            "description": "End the session: releases any held keys and buttons, cancels a waiting confirm card, and clears the overlay. Use it when you are done.",
            "inputSchema": empty(),
            "annotations": { "idempotentHint": true, "openWorldHint": false }
        }
    ])
}
