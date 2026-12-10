//! Port of desktop_notify.py: interactive org.freedesktop.Notifications popups with action
//! buttons and (on Plasma) inline reply. Button presses / replies come back via `on_event`.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use base64::Engine;
use futures_util::StreamExt;
use serde_json::{json, Value};
use sha1::{Digest, Sha1};
use tracing::warn;
use zbus::zvariant::Value as ZValue;

const IFACE: &str = "org.freedesktop.Notifications";
const PATH: &str = "/org/freedesktop/Notifications";
const DESKTOP_ENTRY: &str = "xyz.pearos.PearConnect";

pub fn icon_dir() -> PathBuf {
    crate::paths::cache_dir().join("icons")
}

/// `(kind: "action" | "reply", context, value)`.
pub type PopupEventFn = Arc<dyn Fn(String, Value, String) + Send + Sync>;

/// Keyword arguments of Python `DesktopNotifier.show`.
#[derive(Debug, Clone, Default)]
pub struct NotifyOptions {
    pub actions: Vec<(String, String)>,
    pub icon_png_b64: String,
    /// default "PearConnect"
    pub app_name: Option<String>,
    /// default 1
    pub urgency: Option<u8>,
    /// default -1
    pub timeout_ms: Option<i32>,
    pub reply_placeholder: String,
    pub category: String,
    /// Null → {}
    pub context: Value,
}

#[derive(Default)]
struct State {
    ids: HashMap<String, u32>,
    ctx: HashMap<u32, (String, Value)>,
    caps: HashSet<String>,
}

pub struct DesktopNotifier {
    on_event: PopupEventFn,
    conn: Mutex<Option<zbus::Connection>>,
    st: Mutex<State>,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// `GLib.markup_escape_text`.
pub fn markup_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '\'' => out.push_str("&#39;"),
            '"' => out.push_str("&quot;"),
            c if (c as u32) < 0x20 && !matches!(c, '\t' | '\n' | '\r') => out.push_str(&format!("&#x{:x};", c as u32)),
            c => out.push(c),
        }
    }
    out
}

/// Write a base64 PNG to ~/.cache/pearconnect/icons/<sha1[:16]>.png and return its path ("" on failure).
pub fn icon_file(png_b64: &str) -> String {
    icon_file_in(&icon_dir(), png_b64)
}

fn icon_file_in(dir: &std::path::Path, png_b64: &str) -> String {
    if png_b64.is_empty() {
        return String::new();
    }
    let Ok(raw) = base64::engine::general_purpose::STANDARD.decode(png_b64.trim()) else { return String::new() };
    if std::fs::create_dir_all(dir).is_err() {
        return String::new();
    }
    let digest: String = Sha1::digest(&raw).iter().map(|b| format!("{b:02x}")).collect();
    let path = dir.join(format!("{}.png", &digest[..16]));
    if !path.exists() && std::fs::write(&path, &raw).is_err() {
        return String::new();
    }
    path.to_string_lossy().into_owned()
}

impl DesktopNotifier {
    pub fn new(on_event: PopupEventFn) -> Arc<Self> {
        Arc::new(Self { on_event, conn: Mutex::new(None), st: Mutex::new(State::default()) })
    }

    fn conn(&self) -> Option<zbus::Connection> {
        lock(&self.conn).clone()
    }

    /// Connect to the session bus, subscribe to the three signals, read capabilities.
    pub async fn start(self: &Arc<Self>) {
        match self.try_start().await {
            Ok(()) => {}
            Err(e) => {
                warn!("Desktop notifications unavailable: {e}");
                *lock(&self.conn) = None;
            }
        }
    }

    async fn try_start(self: &Arc<Self>) -> anyhow::Result<()> {
        let conn = zbus::Connection::session().await?;
        let rule = zbus::MatchRule::builder()
            .msg_type(zbus::message::Type::Signal)
            .interface(IFACE)?
            .path(PATH)?
            .build();
        let mut stream = zbus::MessageStream::for_match_rule(rule, &conn, None).await?;
        let me = Arc::downgrade(self);
        tokio::spawn(async move {
            while let Some(msg) = stream.next().await {
                let Ok(msg) = msg else { continue };
                let Some(me) = me.upgrade() else { break };
                me.on_signal(&msg);
            }
        });
        *lock(&self.conn) = Some(conn.clone());
        let reply = tokio::time::timeout(
            Duration::from_secs(2),
            conn.call_method(Some(IFACE), PATH, Some(IFACE), "GetCapabilities", &()),
        )
        .await??;
        let caps: Vec<String> = reply.body().deserialize()?;
        lock(&self.st).caps = caps.into_iter().collect();
        Ok(())
    }

    fn on_signal(&self, msg: &zbus::Message) {
        let header = msg.header();
        let Some(member) = header.member().map(|m| m.as_str().to_string()) else { return };
        let body = msg.body();
        match member.as_str() {
            "NotificationClosed" => {
                let Ok((nid, _reason)) = body.deserialize::<(u32, u32)>() else { return };
                let mut st = lock(&self.st);
                if let Some((tag, _)) = st.ctx.remove(&nid) {
                    if st.ids.get(&tag) == Some(&nid) {
                        st.ids.remove(&tag);
                    }
                }
            }
            "ActionInvoked" | "NotificationReplied" => {
                let Ok((nid, value)) = body.deserialize::<(u32, String)>() else { return };
                let entry = lock(&self.st).ctx.get(&nid).cloned();
                let Some((_, ctx)) = entry else { return };
                let kind = if member == "NotificationReplied" { "reply" } else { "action" };
                (self.on_event)(kind.to_string(), ctx, value);
            }
            _ => {}
        }
    }

    pub fn supports_inline_reply(&self) -> bool {
        lock(&self.st).caps.contains("inline-reply")
    }

    /// Show or replace (same `tag`) a popup.
    pub async fn show(&self, tag: &str, summary: &str, body: &str, opts: NotifyOptions) {
        let Some(conn) = self.conn() else { return };
        let mut acts = opts.actions.clone();
        if !acts.iter().any(|(k, _)| k == "default") {
            // every popup is clickable: Plasma only reacts to a click when "default" is offered
            acts.insert(0, ("default".into(), String::new()));
        }
        let inline = self.supports_inline_reply();
        let flat: Vec<String> = acts
            .into_iter()
            .filter(|(k, _)| k != "inline-reply" || inline)
            .flat_map(|(k, l)| [k, l])
            .collect();
        let mut hints: HashMap<&str, ZValue<'_>> = HashMap::new();
        hints.insert("urgency", ZValue::U8(opts.urgency.unwrap_or(1)));
        hints.insert("desktop-entry", ZValue::from(DESKTOP_ENTRY));
        if !opts.category.is_empty() {
            hints.insert("category", ZValue::from(opts.category.clone()));
        }
        if !opts.reply_placeholder.is_empty() {
            hints.insert("x-kde-reply-placeholder-text", ZValue::from(opts.reply_placeholder.clone()));
        }
        let icon = icon_file(&opts.icon_png_b64);
        if !icon.is_empty() {
            hints.insert("image-path", ZValue::from(icon));
        }
        let replaces = lock(&self.st).ids.get(tag).copied().unwrap_or(0);
        let app_name = opts.app_name.clone().unwrap_or_else(|| "PearConnect".into());
        let escaped = markup_escape(body);
        let args =
            (app_name.as_str(), replaces, DESKTOP_ENTRY, summary, escaped.as_str(), flat, hints, opts.timeout_ms.unwrap_or(-1));
        let call = conn.call_method(Some(IFACE), PATH, Some(IFACE), "Notify", &args);
        let nid: u32 = match tokio::time::timeout(Duration::from_secs(3), call).await {
            Ok(Ok(reply)) => match reply.body().deserialize::<(u32,)>() {
                Ok((n,)) => n,
                Err(e) => {
                    warn!("Desktop notification failed: {e}");
                    return;
                }
            },
            Ok(Err(e)) => {
                warn!("Desktop notification failed: {e}");
                return;
            }
            Err(_) => {
                warn!("Desktop notification failed: timeout");
                return;
            }
        };
        let ctx = if opts.context.is_null() { json!({}) } else { opts.context };
        let mut st = lock(&self.st);
        if let Some(old) = st.ids.get(tag).copied() {
            if old != nid {
                st.ctx.remove(&old);
            }
        }
        st.ids.insert(tag.to_string(), nid);
        st.ctx.insert(nid, (tag.to_string(), ctx));
    }

    pub async fn close(&self, tag: &str) {
        let nid = {
            let mut st = lock(&self.st);
            let Some(nid) = st.ids.remove(tag) else { return };
            st.ctx.remove(&nid);
            nid
        };
        let Some(conn) = self.conn() else { return };
        if nid == 0 {
            return;
        }
        let args = (nid,);
        let call = conn.call_method(Some(IFACE), PATH, Some(IFACE), "CloseNotification", &args);
        let _ = tokio::time::timeout(Duration::from_secs(2), call).await;
    }

    pub async fn close_prefix(&self, prefix: &str) {
        let tags: Vec<String> = lock(&self.st).ids.keys().filter(|t| t.starts_with(prefix)).cloned().collect();
        for t in tags {
            self.close(&t).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escape_and_icon() {
        assert_eq!(markup_escape("a<b>&'\""), "a&lt;b&gt;&amp;&#39;&quot;");
        let d = tempfile::tempdir().unwrap();
        let png = base64::engine::general_purpose::STANDARD.encode(b"\x89PNGfake");
        let p = icon_file_in(d.path(), &png);
        assert!(p.ends_with(".png"));
        assert_eq!(std::fs::read(&p).unwrap(), b"\x89PNGfake");
        assert_eq!(icon_file_in(d.path(), ""), "");
        assert_eq!(icon_file_in(d.path(), "!!!"), "");
    }

    #[tokio::test]
    async fn show_without_bus_is_noop() {
        let n = DesktopNotifier::new(Arc::new(|_, _, _| {}));
        n.show("t", "s", "b", NotifyOptions::default()).await;
        n.close("t").await;
        assert!(!n.supports_inline_reply());
    }
}
