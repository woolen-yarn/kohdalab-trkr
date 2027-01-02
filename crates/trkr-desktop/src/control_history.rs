//! Durable admission fence for authenticated operations. Never persist credentials,
//! payloads or native replies. A partial record remains a consumed request ID.
use serde_json::{Value, json};
use std::{
    collections::VecDeque,
    fs::{self, File},
    io::{self, Write},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

// The in-memory cache is shared only by connections to this GUI instance.
// Exact matches include the client, lease and payload. Never enqueue a retry.
type Recent = Arc<Mutex<VecDeque<(Value, Value)>>>;
pub(super) struct Ticket {
    file: File,
    request: Value,
    recent: Recent,
}
fn identity(body: &Value) -> Value {
    let mut request = body.clone();
    if let Some(obj) = request.as_object_mut() {
        obj.remove("token");
        obj.remove("dispatch_before_ms");
    }
    request
}

#[derive(Clone)]
pub(super) struct Ledger {
    recent: Recent,
    root: PathBuf,
    instance: String,
}

fn key(id: &str) -> Option<String> {
    if id.is_empty() || id.len() > 120 {
        return None;
    }
    let hex = id
        .strip_prefix("urn:uuid:")
        .unwrap_or(id)
        .trim_matches(['{', '}'])
        .replace('-', "");
    if hex.len() == 32 && hex.bytes().all(|c| c.is_ascii_hexdigit()) {
        return Some(hex.to_ascii_lowercase());
    }
    Some(format!(
        "raw-{}",
        id.bytes().map(|v| format!("{v:02x}")).collect::<String>()
    ))
}

fn error(code: &str, message: &str) -> Value {
    json!({"ok":false,"error_code":code,"error":message})
}

impl Ledger {
    pub(super) fn new(directory: &Path, app: &str, instance: &str) -> Self {
        let base = if directory.ends_with("run") {
            directory.parent().unwrap_or(directory)
        } else {
            directory
        };
        Self {
            root: base.join("control-history").join(app),
            instance: instance.into(),
            recent: Recent::default(),
        }
    }

    /// Run on the peer thread, after authentication and before queue admission.
    pub(super) fn admit(&self, body: &Value) -> Result<Option<Ticket>, Value> {
        let method = body
            .get("method")
            .or_else(|| body.get("action"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let op = method.strip_prefix("control.").unwrap_or(method);
        if matches!(
            op,
            "describe"
                | "capabilities"
                | "status"
                | "config"
                | "result"
                | "output"
                | "devices"
                | "preview"
                | "plan"
                | "spectrum"
                | "background"
                | "shutter"
                | "heartbeat"
                | "release"
                | "stop"
                | "close"
                | "close_all"
                | "reset"
                | "gate_output_off"
                | "disconnect_gate"
                | "alignment_keepalive"
                | "output_off"
                | "emergency_stop"
                | "abort"
                | "disconnect"
                | "stop_log"
        ) {
            return Ok(None);
        }
        let Some(id) = body["request_id"].as_str() else {
            return Ok(None);
        };
        let Some(name) = key(id) else {
            return Err(error("invalid_request", "Invalid operation ID"));
        };
        if op.len() > 64 || !op.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
            return Err(error("invalid_request", "Invalid operation name"));
        }
        let root = self.root.join(&name[..2]);
        let failed = |_: io::Error| {
            error(
                "storage",
                "Cannot persist operation ID; nothing was dispatched",
            )
        };
        fs::create_dir_all(&root).map_err(failed)?;
        let mut file = match File::create_new(root.join(name)) {
            Ok(f) => f,
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                return Err(error(
                    "request_id_conflict",
                    "Operation ID already reserved; query the original result. Do not replay.",
                ));
            }
            Err(e) => return Err(failed(e)),
        };
        let client = body
            .get("client_id")
            .or_else(|| body.get("client"))
            .and_then(Value::as_str)
            .and_then(key);
        writeln!(
            file,
            "{}",
            json!({"instance":self.instance,"client":client,"method":op,"state":"reserved"})
        )
        .map_err(failed)?;
        file.sync_all().map_err(failed)?;
        #[cfg(unix)]
        File::open(root)
            .and_then(|d| d.sync_all())
            .map_err(failed)?;
        Ok(Some(Ticket {
            file,
            request: identity(body),
            recent: self.recent.clone(),
        }))
    }

    pub(super) fn finish(ticket: Option<Ticket>, response: &Value) {
        let Some(Ticket {
            mut file,
            request,
            recent,
        }) = ticket
        else {
            return;
        };
        let result = &response["result"];
        let job = result
            .get("job_id")
            .or_else(|| result.get("id"))
            .and_then(Value::as_str)
            .filter(|s| s.len() <= 128);
        let state = if response["ok"] == true {
            "acknowledged"
        } else {
            "unconfirmed"
        };
        if response["ok"] == true
            && request["method"] != "control.acquire"
            && request["method"] != "acquire"
            && request["action"] != "acquire"
            && request["action"] != "control.acquire"
            && request.to_string().len() + response.to_string().len() <= 65536
            && let Ok(mut cache) = recent.lock()
        {
            if cache.len() >= 128 {
                cache.pop_front();
            }
            cache.push_back((request, response.clone()));
        }
        // The durable admission record remains effective even if this write fails.
        if writeln!(file, "{}", json!({"state":state,"job_id":job}))
            .and_then(|_| file.sync_all())
            .is_err()
        {
            eprintln!("Control result metadata unavailable. Operation ID remains reserved.");
        }
    }

    pub(super) fn lookup(&self, body: &Value) -> Option<Value> {
        if body["method"] != "control.operation" && body["action"] != "control.operation" {
            body.get("request_id")?.as_str()?;
            let request = identity(body);
            let cache = self.recent.lock().ok()?;
            let (_, reply) = cache
                .iter()
                .rev()
                .find(|(previous, _)| previous == &request)?;
            return Some(reply.clone());
        }
        if body.get("control_protocol").is_some_and(|v| v != 1)
            || body.get("method").is_some_and(|v| v != "control.operation")
            || body.get("action").is_some_and(|v| v != "control.operation")
        {
            return Some(error("invalid_request", "Invalid operation query"));
        }
        let unknown = || {
            error(
                "unknown_job",
                "No matching receipt in this GUI instance; do not replay",
            )
        };
        let Some(id) = body["operation_id"].as_str().and_then(key) else {
            return Some(unknown());
        };
        let Some(client) = body["client_id"].as_str().and_then(key) else {
            return Some(unknown());
        };
        let Ok(data) = fs::read_to_string(self.root.join(&id[..2]).join(id)) else {
            return Some(unknown());
        };
        let mut lines = data.lines();
        let Some(header) = lines
            .next()
            .and_then(|s| serde_json::from_str::<Value>(s).ok())
        else {
            return Some(unknown());
        };
        if header["instance"] != self.instance || header["client"] != client {
            return Some(unknown());
        }
        let mut status = lines
            .next()
            .and_then(|s| serde_json::from_str::<Value>(s).ok())
            .unwrap_or_else(|| json!({"state":"unconfirmed","job_id":null}));
        status["operation_id"] = body["operation_id"].clone();
        status["instance_id"] = json!(self.instance);
        status["method"] = header["method"].clone();
        Some(json!({"ok":true,"result":status}))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn identical_requests_return_only_a_cached_receipt() {
        let dir = tempfile::tempdir().unwrap();
        let ledger = Ledger::new(dir.path(), "test", "first");
        let body = json!({"method":"control.start","request_id":"same","client_id":"a","lease":"l","value":1});
        let ticket = ledger.admit(&body).unwrap();
        assert!(ledger.lookup(&body).is_none());
        Ledger::finish(ticket, &json!({"ok":true,"result":{"job_id":"job"}}));
        assert_eq!(
            ledger.clone().lookup(&body).unwrap()["result"]["job_id"],
            "job"
        );
        for field in ["client_id", "lease", "value", "method"] {
            let mut other = body.clone();
            other[field] = json!("changed");
            assert!(ledger.lookup(&other).is_none());
            assert!(ledger.admit(&other).is_err());
        }
        let restarted = Ledger::new(dir.path(), "test", "second");
        assert!(restarted.lookup(&body).is_none());
        assert!(restarted.admit(&body).is_err());
    }
    #[test]
    fn simultaneous_admission_is_exclusive_and_history_failure_blocks_only_operations() {
        let dir = tempfile::tempdir().unwrap();
        let ledger = Ledger::new(dir.path(), "app", "instance");
        let mut peers = Vec::new();
        for _ in 0..8 {
            let peer = ledger.clone();
            peers.push(std::thread::spawn(move || {
                peer.admit(&json!({"method":"control.capture","request_id":"123"}))
                    .is_ok()
            }));
        }
        assert_eq!(
            peers
                .into_iter()
                .map(|p| p.join().unwrap())
                .filter(|&ok| ok)
                .count(),
            1
        );
        let blocked = dir.path().join("blocked");
        fs::write(&blocked, b"").unwrap();
        let broken = Ledger::new(&blocked, "app", "instance");
        assert!(
            broken
                .admit(&json!({"method":"control.run","request_id":"op"}))
                .is_err()
        );
        assert!(
            broken
                .admit(&json!({"method":"control.gate_output_off","request_id":"op"}))
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn restart_and_lost_ack_never_replay_or_expose_credentials() {
        let dir = tempfile::tempdir().unwrap();
        let a = Ledger::new(dir.path(), "test", "first");
        let b = Ledger::new(dir.path(), "test", "second");
        let mut body = json!({"method":"control.start","client_id":"client","request_id":"A0000000-0000-0000-0000-000000000001","token":"secret","lease":"hidden","args":"private"});
        let ticket = a.admit(&body).unwrap();
        assert!(b.admit(&body).is_err());
        body["request_id"] = json!("a0000000000000000000000000000001");
        assert!(a.admit(&body).is_err());
        let query = json!({"method":"control.operation","operation_id":body["request_id"],"client_id":"client"});
        assert_eq!(a.lookup(&query).unwrap()["result"]["state"], "unconfirmed");
        Ledger::finish(ticket, &json!({"ok":true,"result":{"job_id":"run"}}));
        assert_eq!(a.lookup(&query).unwrap()["result"]["job_id"], "run");
        assert_eq!(b.lookup(&query).unwrap()["ok"], false);
        let data = fs::read_to_string(a.root.join("a0").join(body["request_id"].as_str().unwrap()))
            .unwrap();
        for word in ["secret", "hidden", "private"] {
            assert!(!data.contains(word));
        }
        for op in [
            "stop",
            "release",
            "close_all",
            "heartbeat",
            "status",
            "result",
        ] {
            body["method"] = json!(format!("control.{op}"));
            assert!(b.admit(&body).unwrap().is_none());
        }
    }
}
