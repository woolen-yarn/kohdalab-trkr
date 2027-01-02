//! The GUI owns all hardware. A renewable Python lease serializes edits and
//! operations; tagged worker completions cannot be confused with idle updates.
use super::*;
use crate::engine::AlignmentAction;
use crate::remote::Server;
const LEASE: Duration = Duration::from_secs(6);
/// A Jog is continuous physical motion, unlike a finite measurement or Step.
/// It therefore needs a short, operation-specific renewal independent of the
/// ordinary Python ownership heartbeat.
const ALIGNMENT_KEEPALIVE: Duration = Duration::from_millis(300);
#[derive(Debug)]
struct ApiError {
    code: &'static str,
    message: String,
}
impl ApiError {
    fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}
impl From<String> for ApiError {
    fn from(message: String) -> Self {
        Self::new("invalid_request", message)
    }
}
impl From<&str> for ApiError {
    fn from(message: &str) -> Self {
        Self::from(message.to_owned())
    }
}
#[derive(Clone, Copy, Default, serde::Serialize)]
struct StopPolicy {
    stop_on_disconnect: bool,
    stop_on_error: bool,
    stop_on_timeout: bool,
}
impl StopPolicy {
    fn from_body(body: &Value) -> Result<Self, String> {
        Ok(Self {
            stop_on_disconnect: bool_field(body, "stop_on_disconnect", false)?,
            stop_on_error: bool_field(body, "stop_on_error", false)?,
            stop_on_timeout: bool_field(body, "stop_on_timeout", false)?,
        })
    }
}
struct Owner {
    id: String,
    lease: String,
    label: String,
    until: Instant,
    released: bool,
    policy: StopPolicy,
}
pub(super) struct Bridge {
    server: Server,
    runs: VecDeque<Value>,
    active: Option<String>,
    used_ids: std::collections::HashSet<String>,
    requests: std::collections::HashMap<String, Value>,
    owner: Option<Owner>,
    revoked: std::collections::HashSet<String>,
    alignment_keepalive: Option<(String, Instant)>,
}
impl Bridge {
    fn new(server: Server) -> Self {
        Self {
            server,
            runs: VecDeque::new(),
            active: None,
            used_ids: Default::default(),
            requests: Default::default(),
            owner: None,
            revoked: Default::default(),
            alignment_keepalive: None,
        }
    }
    fn tick(&mut self) {
        if self.active.is_none()
            && self
                .owner
                .as_ref()
                .is_some_and(|o| o.released || Instant::now() >= o.until)
        {
            self.owner = None;
        }
    }
    pub(super) fn locked(&self) -> bool {
        self.owner.is_some()
    }
    fn request_stop(&mut self, app: &App, reason: &str) {
        if self.active.is_some() {
            if let Some(run) = self.runs.back_mut() {
                if run["stop_requested"] == true {
                    return;
                }
                run["stop_requested"] = json!(true);
                run["stop_reason"] = json!(reason);
            }
            app.controller.stop();
        }
    }
    fn poll_policy(&mut self, app: &App) {
        if self.owner.as_ref().is_some_and(|o| {
            !o.released && Instant::now() >= o.until && o.policy.stop_on_disconnect
        }) {
            self.request_stop(app, "disconnect");
        }
        if self
            .alignment_keepalive
            .as_ref()
            .is_some_and(|(_, until)| Instant::now() >= *until)
        {
            self.request_stop(app, "alignment_keepalive_expired");
            self.alignment_keepalive = None;
        }
        self.tick();
    }
    fn control(&self) -> Value {
        json!({"owned":self.locked(),"client_id":self.owner.as_ref().map(|o|&o.id),"label":self.owner.as_ref().map(|o|&o.label),
            "status": if self.owner.as_ref().is_some_and(|o|o.released || Instant::now()>=o.until) {"detached"} else if self.locked() {"python"} else {"idle"},"active_run":self.active.as_ref().and_then(|id|self.run(id).ok()),"stop_policy":self.owner.as_ref().map(|o|o.policy)})
    }

    fn common_existing_receipt(action: &str, native: Value) -> Value {
        let id = native["id"].as_str().unwrap_or_default().to_owned();
        let kind = native["kind"].as_str().unwrap_or(action).to_owned();
        let state = native["status"].as_str().unwrap_or("error").to_owned();
        let cleanup = Self::control_cleanup(&state);
        kohdalab_control_protocol::receipt(&id, &kind, &state, cleanup, None, native)
    }
    /// Common release receipt. With no active job the lease alone is returned.
    /// A job that release asked to stop keeps `cleanup: "pending"` until its
    /// own receipt is terminal. A job that intentionally continues under
    /// `on_release: "continue"` needs no release cleanup: it is reported as
    /// `continuing` with its unchanged job receipt (whose cleanup stays
    /// `pending`), so clients neither wait for nor misreport its completion.
    fn common_release(&self, native: Value) -> Value {
        let Some(id) = self.active.as_deref() else {
            return json!({"released":true,"cleanup":"verified","continuing":false,"native":native});
        };
        let run = self
            .run(id)
            .unwrap_or_else(|_| json!({"id":id,"status":"running"}));
        let stop_requested = run["stop_requested"] == true;
        let kind = run["kind"].as_str().unwrap_or("run").to_owned();
        let state = run["status"].as_str().unwrap_or("running").to_owned();
        let job = kohdalab_control_protocol::receipt(
            id,
            &kind,
            &state,
            Self::control_cleanup(&state),
            None,
            run,
        );
        json!({"released":true,"cleanup":if stop_requested {"pending"} else {"not_required"},
            "continuing":!stop_requested,"stop_requested":stop_requested,
            "job_id":id,"job":job,"native":native})
    }
    fn control_cleanup(state: &str) -> &'static str {
        match state {
            "completed" | "stopped" => "verified",
            "error" => "unknown",
            _ => "pending",
        }
    }
    pub(super) fn observe(&mut self, event: &Event) {
        let Some(id) = &self.active else {
            return;
        };
        if let Some(run) = self.runs.back_mut() {
            if run["kind"] == "start"
                && let Event::Sample(_) = event
            {
                run["rows"] = json!(run["rows"].as_u64().unwrap_or(0) + 1);
            }
            if let Event::RemoteFinished {
                id: finished,
                phase,
                result,
                error_code,
            } = event
            {
                if finished != id {
                    return;
                }
                match result {
                    Ok((rows, output)) => {
                        run["status"] = json!(if phase == "Stopped" {
                            "stopped"
                        } else {
                            "completed"
                        });
                        run["rows"] = json!(rows);
                        if let Some(output) = output {
                            run["output"] = json!(output);
                        } else if !run["output"]
                            .as_str()
                            .is_some_and(|p| PathBuf::from(p).is_file())
                        {
                            run["output"] = Value::Null;
                        }
                    }
                    Err(error) => {
                        run["status"] = json!("error");
                        run["error"] = json!(error);
                        run["error_code"] = json!(error_code);
                    }
                }
                self.active = None;
                self.alignment_keepalive = None;
            }
        }
        self.tick();
    }
    fn dispatch(&mut self, app: &mut App, request: crate::remote::Request) {
        let result = if Instant::now() >= request.deadline {
            Err(ApiError::new(
                "request_expired",
                "GUI request expired before execution",
            ))
        } else {
            self.handle(app, &request.body)
        };
        let _ = request.reply.send(match result {
            Ok(result) => json!({"ok":true,"result":result}),
            Err(error) => json!({"ok":false,"error":error.message,"error_code":error.code}),
        });
    }
    fn run(&self, id: &str) -> Result<Value, ApiError> {
        self.runs
            .iter()
            .find(|r| r["id"] == id)
            .cloned()
            .ok_or_else(|| ApiError::new("unknown_run", "Unknown or expired run ID"))
    }
    fn idle(&self, app: &App) -> Result<(), ApiError> {
        if app.snapshot.running
            || app.measurement_pending
            || app.pending_device_selection.is_some()
            || (self.owner.is_none() && app.controller.has_pending())
            || self.active.is_some()
        {
            Err(ApiError::new("busy", "GUI is busy"))
        } else {
            Ok(())
        }
    }
    fn require_owner(&self, body: &Value) -> Result<(), ApiError> {
        if self.owner.as_ref().is_some_and(|o| {
            !o.released
                && Instant::now() < o.until
                && body["client_id"].as_str() == Some(o.id.as_str())
                && (!body.get("_control_method").is_some()
                    || body["lease"].as_str() == Some(o.lease.as_str()))
        }) {
            Ok(())
        } else {
            Err(ApiError::new(
                "ownership_lost",
                "Python control is not owned by this client; acquire control first",
            ))
        }
    }
    fn config_view(app: &mut App) -> Result<Value, String> {
        app.sync_all_plans()?;
        Ok(
            json!({"profile":app.settings.raw,"workflow":app.workflow.key(),"source":if app.source_demo {"demo"} else {"hardware"},"config_path":app.config_path}),
        )
    }
    fn request_content(body: &Value) -> Value {
        let mut content = body.clone();
        if let Some(fields) = content.as_object_mut() {
            for key in ["token", "lease", "request_id"] {
                fields.remove(key);
            }
        }
        content
    }
    fn handle(&mut self, app: &mut App, body: &Value) -> Result<Value, ApiError> {
        self.poll_policy(app);
        let action = body["action"].as_str().ok_or("Missing action")?;
        let common = body.get("_control_method").is_some();
        match action {
            "control_describe" => {
                return Ok(json!({
                    "protocol":"kohdalab-control","control_protocol":1,
                    "application":"kohdalab-trkr","application_version":env!("CARGO_PKG_VERSION"),
                    "api_version":1,"methods":["control.describe","control.status","control.plan","control.config","control.output","control.alignment_layout","control.acquire","control.heartbeat","control.release","control.result","control.configure","control.set_plan","control.set_output","control.set_alignment_layout","control.connect","control.select_devices","control.disconnect","control.start","control.stop","control.move","control.initialize","control.alignment","control.alignment_keepalive","control.alignment_reverse","control.read","control.lockin_settings","control.set_lockin","control.auto_lockin"],
                    "safety":{"lease_timeout_seconds":6,"heartbeat_seconds":2,"on_disconnect":"continue","on_release":"continue","stop_requires_lease":true,"alignment_jog":{"keepalive_milliseconds":300,"renewal_recommended_milliseconds":100,"on_keepalive_expiry":"stop","on_release":"stop"},"stop_policy_defaults":{"stop_on_disconnect":false,"stop_on_error":false,"stop_on_timeout":false}},
                    "native":{"actions":["status","plan","config","output","alignment_layout","result","acquire","heartbeat","release","start","stop","connect","select_devices","disconnect","move","initialize","alignment","alignment_keepalive","alignment_reverse","read","lockin_settings","set_lockin","auto_lockin"]}
                }));
            }
            "control_status" => {
                return Ok(
                    json!({"phase":if self.active.is_some(){"running"}else{"ready"},"busy":self.active.is_some()||app.snapshot.running||app.measurement_pending,"ownership":self.control(),"cleanup":"not_required","native":self.control()}),
                );
            }
            "control_result" => {
                let id = body["run_id"].as_str().ok_or("Missing run_id")?;
                let native = self.run(id)?;
                let state = native["status"].as_str().unwrap_or("error").to_owned();
                let kind = native["kind"].as_str().unwrap_or("run").to_owned();
                let cleanup = Self::control_cleanup(&state);
                return Ok(kohdalab_control_protocol::receipt(
                    id, &kind, &state, cleanup, None, native,
                ));
            }
            "status" => {
                return Ok(
                    json!({"snapshot":app.snapshot,"active_run":self.active.as_ref().and_then(|id|self.run(id).ok()),"control":self.control()}),
                );
            }
            "plan" => {
                let w = selected_workflow(body, app.workflow)?;
                return Ok(
                    json!({"workflow":w.key(),"plan":app.plans[App::ix(w)],"source":app.source()}),
                );
            }
            "config" => return Ok(Self::config_view(app)?),
            "output" => {
                let w = selected_workflow(body, app.workflow)?;
                let o = &app.outputs[App::ix(w)];
                return Ok(
                    json!({"dir":o.dir,"filename":o.filename,"auto_timestamp_suffix":o.auto_timestamp_suffix}),
                );
            }
            "alignment_layout" => return Ok(app.alignment_layout_value()?),
            "result" => return self.run(body["run_id"].as_str().ok_or("Missing run_id")?),
            "acquire" => {
                let id = body["client_id"].as_str().ok_or("Missing client_id")?;
                uuid::Uuid::parse_str(id).map_err(|_| "client_id must be a UUID")?;
                let policy = StopPolicy::from_body(body)?;
                if self.revoked.contains(id) {
                    return Err(ApiError::new(
                        "ownership_lost",
                        "Control was returned to the GUI; create a new client to acquire again",
                    ));
                }
                if let Some(owner) = &mut self.owner {
                    if owner.id != id || owner.released {
                        return Err(ApiError::new(
                            "ownership_lost",
                            "Python control belongs to another client or is finishing",
                        ));
                    }
                    if common
                        && body.get("lease").and_then(Value::as_str) != Some(owner.lease.as_str())
                    {
                        return Err(ApiError::new(
                            "invalid_lease",
                            "Lease does not match the current owner",
                        ));
                    }
                    owner.until = Instant::now() + LEASE;
                    owner.policy = policy;
                } else {
                    self.idle(app)?;
                    if app.snapshot_copy.is_some() {
                        return Err(
                            "Wait for the GUI snapshot copy before acquiring Python control".into(),
                        );
                    }
                    if app.dialog.is_some()
                        || app.initialize_axis.is_some()
                        || app.measurement_settings.is_some()
                        || app.inventory_dialog.is_some()
                    {
                        return Err("Close the GUI dialog before acquiring Python control".into());
                    }
                    let label = body
                        .get("label")
                        .and_then(Value::as_str)
                        .unwrap_or("Python");
                    if label.chars().count() > 48 {
                        return Err("Client label is limited to 48 characters".into());
                    }
                    self.owner = Some(Owner {
                        id: id.into(),
                        lease: uuid::Uuid::new_v4().to_string(),
                        label: label.into(),
                        until: Instant::now() + LEASE,
                        released: false,
                        policy,
                    });
                }
                let mut result = self.control();
                if common {
                    let native = result.clone();
                    result["client_id"] = json!(id);
                    result["lease"] = json!(self.owner.as_ref().map(|o| &o.lease));
                    result["heartbeat_seconds"] = json!(2);
                    result["timeout_seconds"] = json!(6);
                    result["native"] = native;
                }
                return Ok(result);
            }
            "heartbeat" => {
                self.require_owner(body)?;
                self.owner.as_mut().unwrap().until = Instant::now() + LEASE;
                return Ok(self.control());
            }
            "release" => {
                self.require_owner(body)?;
                let reason = body
                    .get("reason")
                    .and_then(Value::as_str)
                    .unwrap_or("disconnect");
                if !matches!(reason, "disconnect" | "python_error") {
                    return Err("release reason must be disconnect or python_error".into());
                }
                let policy = self.owner.as_ref().unwrap().policy;
                let alignment_jog = self.alignment_keepalive.is_some();
                if alignment_jog {
                    // A held physical motion is deliberately different from a
                    // measurement: releasing its owner must always stop it.
                    self.request_stop(
                        app,
                        if reason == "python_error" {
                            "alignment_python_error"
                        } else {
                            "alignment_owner_released"
                        },
                    );
                } else if policy.stop_on_disconnect
                    || (reason == "python_error" && policy.stop_on_error)
                {
                    self.request_stop(app, reason);
                }
                self.alignment_keepalive = None;
                self.owner.as_mut().unwrap().released = true;
                self.tick();
                let native = self.control();
                return if common {
                    Ok(self.common_release(native))
                } else {
                    Ok(native)
                };
            }
            _ => {}
        }
        self.require_owner(body)?;
        if action == "alignment_keepalive" {
            let id = body["run_id"].as_str().ok_or("Missing run_id")?;
            if self.active.as_deref() != Some(id)
                || !self
                    .alignment_keepalive
                    .as_ref()
                    .is_some_and(|(active, _)| active == id)
            {
                return Err(ApiError::new(
                    "unknown_run",
                    "Alignment Jog is no longer active",
                ));
            }
            app.controller.renew_hold();
            self.alignment_keepalive = Some((id.into(), Instant::now() + ALIGNMENT_KEEPALIVE));
            return Ok(json!({"run_id":id,"alive":true,"keepalive_milliseconds":300}));
        }
        if action == "stop" {
            let id = body["run_id"].as_str().ok_or("Missing run_id")?;
            let result = self.run(id)?;
            if self.active.as_deref() != Some(id) {
                return if common {
                    Ok(
                        json!({"requested":false,"job_id":id,"cleanup":if result["status"] == "error" {"unknown"} else {"verified"},"native":result}),
                    )
                } else {
                    Ok(result) // Stopping a terminal receipt is idempotent.
                };
            }
            self.request_stop(app, "requested");
            if self
                .alignment_keepalive
                .as_ref()
                .is_some_and(|(active, _)| active == id)
            {
                self.alignment_keepalive = None;
            }
            return if common {
                Ok(json!({"requested":true,"job_id":id,"cleanup":"pending","native":result}))
            } else {
                self.run(id)
            };
        }
        // A duplicate job returns its original receipt even while that job runs.
        let job = matches!(
            action,
            "start"
                | "move"
                | "initialize"
                | "alignment"
                | "alignment_reverse"
                | "connect"
                | "select_devices"
                | "disconnect"
                | "read"
                | "lockin_settings"
                | "set_lockin"
                | "auto_lockin"
        );
        let id = if job {
            let id = body["request_id"]
                .as_str()
                .ok_or("Operation requires request_id")?;
            uuid::Uuid::parse_str(id).map_err(|_| "request_id must be a UUID")?;
            if let Ok(existing) = self.run(id) {
                if self.requests.get(id) != Some(&Self::request_content(body)) {
                    return Err(ApiError::new(
                        "request_id_conflict",
                        "Request ID belongs to another operation",
                    ));
                }
                return if common {
                    Ok(Self::common_existing_receipt(action, existing))
                } else {
                    Ok(existing)
                };
            }
            if self.used_ids.contains(id) {
                return Err("Run receipt expired; this request_id cannot be reused".into());
            }
            if self.used_ids.len() >= 100_000 {
                return Err("GUI API session limit reached; restart GUI".into());
            }
            Some(id.to_owned())
        } else {
            None
        };
        self.idle(app)?;
        match action {
            "load_config" | "configure" => {
                let source = match body.get("source") {
                    None | Some(Value::Null) => app.source_demo,
                    Some(Value::String(s)) if s == "demo" => true,
                    Some(Value::String(s)) if s == "hardware" => false,
                    _ => return Err("source must be demo or hardware".into()),
                };
                if source != app.source_demo && app.any_hardware_connected() {
                    return Err("Disconnect devices before changing Demo/hardware source".into());
                }
                let remember_file_path = action == "load_config" && !source && !app.demo_viewer;
                let loaded = if action == "load_config" {
                    let path = body["path"].as_str().ok_or("Missing config path")?;
                    Some((
                        Settings::load(std::path::Path::new(path))?,
                        Some(path.to_owned()),
                    ))
                } else if let Some(profile) = body.get("profile").filter(|p| !p.is_null()) {
                    Some((Settings::from_value(profile.clone())?, None))
                } else {
                    None
                };
                if let Some((settings, path)) = loaded {
                    if app.any_hardware_connected() {
                        return Err(
                            "Disconnect devices before replacing the hardware profile".into()
                        );
                    }
                    app.settings = settings;
                    if let Some(path) = path {
                        app.config_path = path;
                    }
                    app.hydrate();
                    app.device_feedback.clear();
                    app.note(if action == "load_config" {
                        format!("Loaded configuration: {}", app.config_path)
                    } else {
                        "Python configuration applied".into()
                    });
                }
                if source && app.any_hardware_connected() {
                    return Err("Disconnect hardware before selecting Demo".into());
                }
                app.source_demo = source;
                if remember_file_path {
                    app.remember_config_path();
                }
                return Ok(Self::config_view(app)?);
            }
            "set_plan" => {
                let plan: Plan = serde_json::from_value(body["plan"].clone())
                    .map_err(|e| format!("Invalid plan: {e}"))?;
                if body.get("workflow").is_some_and(|w| !w.is_null())
                    && selected_workflow(body, app.workflow)? != plan.workflow
                {
                    return Err("Plan workflow mismatch".into());
                }
                app.sync_all_plans()?;
                let mut settings = app.settings.clone();
                settings.set_plan(&plan)?;
                let index = App::ix(plan.workflow);
                app.settings = settings;
                // `set_plan` records the zero on the physical device selected
                // by its workflow. Refresh the UI inventory before a later
                // config/status query can absorb an older displayed zero.
                app.inventory = crate::inventory::Inventory::from_profile(&app.settings.raw)?;
                app.refresh_plan_coordinates()?;
                app.plans[index] = app.settings.plan(plan.workflow)?;
                if app.workflow == plan.workflow {
                    app.select_plot_axes();
                }
                return Ok(Self::config_view(app)?);
            }
            "set_output" => {
                let w = selected_workflow(body, app.workflow)?;
                let mut o = app.outputs[App::ix(w)].clone();
                if let Some(dir) = body.get("dir") {
                    o.dir = dir
                        .as_str()
                        .filter(|s| !s.trim().is_empty())
                        .ok_or("dir must be nonempty")?
                        .into();
                }
                if let Some(name) = body.get("filename") {
                    let name = name
                        .as_str()
                        .map(str::trim)
                        .ok_or("filename must be a string")?;
                    let stem = if name.to_ascii_lowercase().ends_with(".csv") {
                        &name[..name.len() - 4]
                    } else {
                        name
                    };
                    if stem.is_empty() || stem.contains(['/', '\\']) {
                        return Err("filename must be a basename; use dir for the directory".into());
                    }
                    o.filename = stem.into();
                }
                if let Some(auto) = body.get("auto_timestamp_suffix") {
                    o.auto_timestamp_suffix = auto
                        .as_bool()
                        .ok_or("auto_timestamp_suffix must be boolean")?;
                }
                app.outputs[App::ix(w)] = o;
                app.sync_output(w);
                return self.handle(app, &json!({"action":"output","workflow":w.key()}));
            }
            "set_alignment_layout" => {
                let layout = body.get("layout").ok_or("Missing alignment layout")?;
                return Ok(app.set_alignment_layout_value(layout)?);
            }
            _ => {}
        }
        let id = id.ok_or("Unknown GUI API action")?;
        let mut output = None;
        if action == "start" {
            let workflow = selected_workflow(body, app.workflow)?;
            let plan: Plan = if body.get("plan").is_some_and(|p| !p.is_null()) {
                serde_json::from_value(body["plan"].clone())
                    .map_err(|e| format!("Invalid plan: {e}"))?
            } else {
                app.plans[App::ix(workflow)].clone()
            };
            if plan.workflow != workflow {
                return Err("Plan workflow does not match selected workflow".into());
            }
            plan.targets()?;
            if !app.source_demo && !app.workflow_connected(&plan) {
                return Err("Connect the required devices before starting".into());
            }
            output = match body.get("output") {
                None | Some(Value::Null) => app.measurement_output_for(workflow),
                Some(Value::String(path)) if !path.trim().is_empty() => Some(PathBuf::from(path)),
                _ => return Err("output must be a CSV path".into()),
            };
            app.begin_measurement_tagged(plan, output.clone(), Some(id.clone()))?;
        } else {
            if action == "connect" && app.source_demo {
                return Err("Select hardware source before connecting devices".into());
            }
            if action == "select_devices" {
                app.sync_all_plans()?;
                let workflow = selected_workflow(body, app.workflow)?;
                let mut ids = app.settings.workflow_device_ids(workflow)?;
                for (field, target) in [
                    ("lockin", &mut ids.lockin),
                    ("delay", &mut ids.delay),
                    ("scanner", &mut ids.scanner),
                ] {
                    if let Some(value) = body.get(field).filter(|v| !v.is_null()) {
                        *target = value
                            .as_str()
                            .filter(|s| !s.trim().is_empty())
                            .ok_or("Device IDs must be nonempty strings")?
                            .to_owned();
                    }
                }
                let mut settings = app.settings.clone();
                settings.set_workflow_devices(workflow, ids)?;
                settings.select_workflow(workflow)?;
                app.request_device_selection(settings, workflow, Some(id.clone()))?;
            } else {
                let command = match action {
                    "connect" if body.get("devices").is_none_or(Value::is_null) => {
                        let (inventory, errors) = app.connection_inventory()?;
                        Command::ConnectInventory { inventory, errors }
                    }
                    "connect" => Command::Connect {
                        config: app.config()?,
                        devices: devices(body, app.configured_devices())?,
                    },
                    "disconnect" if body.get("devices").is_none_or(Value::is_null) => {
                        Command::DisconnectAll
                    }
                    "disconnect" => Command::Disconnect {
                        devices: devices(
                            body,
                            vec![Device::Lockin, Device::T, Device::X, Device::Y],
                        )?,
                    },
                    "read" => Command::Read,
                    "lockin_settings" => Command::LockinSettings,
                    "set_lockin" => Command::SetLockin {
                        setting: body["setting"].as_str().ok_or("Missing setting")?.into(),
                        value: body["value"].clone(),
                    },
                    "auto_lockin" => Command::AutoLockin {
                        action: body["auto_action"]
                            .as_str()
                            .ok_or("Missing auto_action")?
                            .into(),
                    },
                    "move" => {
                        if app.source_demo {
                            return Err("Hardware move is unavailable in Demo mode".into());
                        }
                        let targets: [Option<f64>; 3] = serde_json::from_value(
                            body["targets"].clone(),
                        )
                        .map_err(|_| "targets must be [t, x, y], with null for unchanged axes")?;
                        if targets.iter().all(Option::is_none) {
                            return Err("Select at least one move axis".into());
                        }
                        let coordinate: Coordinate = serde_json::from_value(
                            body.get("coordinate")
                                .cloned()
                                .unwrap_or(json!("measurement")),
                        )
                        .map_err(|e| e.to_string())?;
                        Command::Move {
                            config: app.config()?,
                            targets,
                            coordinate,
                            // Alignment may have a different selected group
                            // from the currently viewed measurement tab.
                            zero: app.selected_zero(),
                            approach: engine::spatial_approach(),
                        }
                    }
                    "initialize" => {
                        if app.source_demo {
                            return Err(
                                "Hardware initialization is unavailable in Demo mode".into()
                            );
                        }
                        let axis = body["axis"]
                            .as_u64()
                            .filter(|a| *a < 3)
                            .ok_or("axis must be 0, 1 or 2")?
                            as usize;
                        Command::Initialize {
                            config: app.config()?,
                            axis,
                            home: bool_field(body, "home", false)?,
                            move_to_origin: bool_field(body, "move_to_origin", true)?,
                        }
                    }
                    "alignment" => {
                        if app.source_demo {
                            return Err("Alignment motion is unavailable in Demo mode".into());
                        }
                        let kind: engine::MotionKind = serde_json::from_value(body["kind"].clone())
                            .map_err(|_| "kind must be delay or scanner")?;
                        let device_id = body["device_id"]
                            .as_str()
                            .filter(|id| !id.trim().is_empty())
                            .ok_or("device_id must be a nonempty registered device ID")?;
                        let action: AlignmentAction =
                            serde_json::from_value(body["motion"].clone())
                                .map_err(|error| format!("Invalid alignment motion: {error}"))?;
                        let axis = match &action {
                            AlignmentAction::Step { axis, amount, .. }
                            | AlignmentAction::Jog { axis, amount, .. } => {
                                if !amount.is_finite() || *amount == 0. {
                                    return Err(
                                        "Alignment increment must be finite and nonzero".into()
                                    );
                                }
                                *axis
                            }
                            AlignmentAction::End { axis, .. }
                            | AlignmentAction::Initialize { axis, .. } => *axis,
                            // GUI-only; `skip_deserializing` keeps it out of
                            // JSON, so the remote API cannot reach this arm.
                            AlignmentAction::MoveTo { .. } => {
                                return Err("Unsupported alignment motion".into());
                            }
                        };
                        let expected = match kind {
                            engine::MotionKind::Delay => 0,
                            engine::MotionKind::Scanner => {
                                if !(1..=2).contains(&axis) {
                                    return Err(
                                        "Scanner alignment axis must be 1 (X) or 2 (Y)".into()
                                    );
                                }
                                axis
                            }
                        };
                        if axis != expected {
                            return Err("Delay alignment axis must be 0 (t)".into());
                        }
                        let state = app
                            .device_state(kind, device_id)
                            .ok_or("Unknown alignment device ID")?;
                        if !state.connected[axis] {
                            return Err("Connect this alignment axis first".into());
                        }
                        Command::Alignment {
                            kind,
                            id: device_id.into(),
                            action,
                        }
                    }
                    "alignment_reverse" => {
                        if app.source_demo {
                            return Err("Alignment direction is unavailable in Demo mode".into());
                        }
                        let kind: engine::MotionKind = serde_json::from_value(body["kind"].clone())
                            .map_err(|_| "kind must be delay or scanner")?;
                        let device_id = body["device_id"]
                            .as_str()
                            .filter(|id| !id.trim().is_empty())
                            .ok_or("device_id must be a nonempty registered device ID")?;
                        let axis = body["axis"]
                            .as_u64()
                            .and_then(|axis| usize::try_from(axis).ok())
                            .ok_or("axis must be an integer")?;
                        match kind {
                            engine::MotionKind::Delay if axis != 0 => {
                                return Err("Delay alignment axis must be 0 (t)".into());
                            }
                            engine::MotionKind::Scanner if !(1..=2).contains(&axis) => {
                                return Err("Scanner alignment axis must be 1 (X) or 2 (Y)".into());
                            }
                            _ => {}
                        }
                        let state = app
                            .device_state(kind, device_id)
                            .ok_or("Unknown alignment device ID")?;
                        if !state.connected[axis] {
                            return Err("Connect this alignment axis first".into());
                        }
                        Command::ReverseDirection {
                            kind,
                            id: device_id.into(),
                            axis,
                        }
                    }
                    _ => return Err("Unknown GUI API action".into()),
                };
                let alignment_jog = matches!(
                    command,
                    Command::Alignment {
                        action: AlignmentAction::Jog { .. },
                        ..
                    }
                );
                let alignment_reverse = match &command {
                    Command::ReverseDirection { kind, id, axis } => {
                        Some((*kind, id.clone(), *axis))
                    }
                    _ => None,
                };
                let motion = matches!(
                    command,
                    Command::Move { .. } | Command::Initialize { .. } | Command::Alignment { .. }
                );
                if alignment_jog {
                    // Renew before enqueue: the worker may begin before this call returns.
                    app.controller.renew_hold();
                }
                if let Err(error) = app.controller.send_remote(id.clone(), command) {
                    if alignment_jog {
                        app.controller.clear_hold_lease();
                    }
                    return Err(error.into());
                }
                if alignment_jog {
                    self.alignment_keepalive =
                        Some((id.clone(), Instant::now() + ALIGNMENT_KEEPALIVE));
                }
                if let Some((kind, device_id, axis)) = alignment_reverse {
                    app.device_feedback
                        .pending_direction(kind, &device_id, axis);
                }
                if motion {
                    app.snapshot.running = true;
                }
            }
        }
        let receipt = json!({"id":id,"status":"running","rows":0,"output":output,"error":null,"error_code":null,"stop_requested":false,"stop_reason":null,"kind":action});
        if self.runs.len() == 32
            && let Some(old) = self.runs.pop_front()
            && let Some(old_id) = old["id"].as_str()
        {
            self.requests.remove(old_id);
        }
        self.requests
            .insert(id.clone(), Self::request_content(body));
        self.runs.push_back(receipt.clone());
        self.used_ids.insert(id.clone());
        self.active = Some(id);
        if common {
            Ok(kohdalab_control_protocol::receipt(
                self.active.as_deref().unwrap_or(""),
                action,
                "running",
                "pending",
                None,
                receipt,
            ))
        } else {
            Ok(receipt)
        }
    }
    pub(super) fn take_control(&mut self, app: &App) {
        if let Some(owner) = &mut self.owner {
            self.revoked.insert(owner.id.clone());
            owner.released = true;
        }
        if self.active.is_some() {
            app.controller.stop();
        }
        self.alignment_keepalive = None;
        self.tick();
    }
}
const BANNER_TITLE: &str = "External control";
/// Existing dark semantic palette: information accent, muted detail, warning.
const BANNER_ACCENT: Color32 = Color32::from_rgb(102, 174, 255);
const BANNER_MUTED: Color32 = Color32::from_rgb(153, 157, 168);
const BANNER_WARNING: Color32 = Color32::from_rgb(245, 183, 82);
/// Banner status text and tone; `phase` is the GUI's measurement phase.
fn banner_status(control: &Value, phase: &str) -> (String, Color32) {
    let run = &control["active_run"];
    let activity = match run["kind"].as_str() {
        Some("start" | "move" | "initialize") if !phase.is_empty() => phase,
        Some("start") => "Measuring",
        Some("move" | "initialize" | "alignment" | "alignment_reverse") => "Moving",
        Some("connect" | "select_devices") => "Connecting devices",
        Some("disconnect") => "Disconnecting devices",
        Some("set_lockin") => "Updating lock-in",
        Some("auto_lockin") => "Lock-in auto adjustment",
        Some("lockin_settings") => "Reading lock-in settings",
        Some("read") => "Reading devices",
        _ => "Waiting for commands",
    };
    let client = control["label"].as_str().unwrap_or("Python");
    if control["status"] == "detached" {
        let action = if run["stop_requested"] == true {
            "stopping"
        } else {
            "finishing"
        };
        (
            format!("{client} released · {action}: {activity} · GUI locked until done"),
            BANNER_WARNING,
        )
    } else {
        (
            format!("{client} · {activity} · GUI controls locked"),
            BANNER_MUTED,
        )
    }
}
fn bool_field(body: &Value, key: &str, default: bool) -> Result<bool, String> {
    body.get(key).map_or(Ok(default), |v| {
        v.as_bool().ok_or_else(|| format!("{key} must be boolean"))
    })
}
fn devices(body: &Value, default: Vec<Device>) -> Result<Vec<Device>, String> {
    match body.get("devices") {
        None | Some(Value::Null) => Ok(default),
        Some(value) => {
            serde_json::from_value(value.clone()).map_err(|e| format!("Invalid devices: {e}"))
        }
    }
}
fn selected_workflow(body: &Value, current: Workflow) -> Result<Workflow, String> {
    match body.get("workflow") {
        None | Some(Value::Null) => Ok(current),
        Some(Value::String(key)) => Workflow::ALL
            .into_iter()
            .find(|w| w.key() == key)
            .ok_or_else(|| "Unknown workflow".into()),
        _ => Err("workflow must be a workflow key".into()),
    }
}
impl App {
    pub fn enable_remote(&mut self, server: Result<Server, String>) {
        match server {
            Ok(server) => self.remote = Some(Bridge::new(server)),
            Err(error) => self.note(format!("Python API unavailable: {error}")),
        }
    }
    pub(super) fn poll_remote(&mut self) {
        let Some(mut bridge) = self.remote.take() else {
            return;
        };
        bridge.poll_policy(self);
        for _ in 0..8 {
            let Ok(request) = bridge.server.requests.try_recv() else {
                break;
            };
            bridge.dispatch(self, request);
        }
        self.remote = Some(bridge);
    }
    pub(super) fn python_operation_pending(&self) -> bool {
        self.remote.as_ref().is_some_and(|r| r.active.is_some())
    }
    pub(super) fn python_locked(&self) -> bool {
        self.remote.as_ref().is_some_and(Bridge::locked)
    }
    pub(super) fn python_banner(&mut self, root: &mut egui::Ui) {
        if !self.python_locked() {
            return;
        }
        let control = self.remote.as_ref().unwrap().control();
        let (status, tone) = banner_status(&control, self.snapshot.phase.as_str());
        let mut stop = false;
        let mut takeover = false;
        egui::Panel::top("python-control-status")
            .frame(
                egui::Frame::new()
                    .fill(PANEL)
                    .stroke(egui::Stroke::new(1.0_f32, BORDER))
                    .inner_margin(egui::Margin::symmetric(12, 6)),
            )
            .show(root, |ui| {
                // Fixed reading order: who controls, what it is doing, then
                // the GUI's own Stop and the ownership override.
                //
                // The panel's own rect can be wider than the window (fixed-size
                // content widens its claimed width), so bound the layout by
                // the actual viewport. The frame margin is symmetric: mirror
                // the left inset on the right edge.
                let content = ui.ctx().content_rect();
                let left = ui.max_rect().left();
                let right = content.right() - (left - content.left());
                let width = (right - left).max(0.);
                ui.set_max_width(width);

                let title = egui::RichText::new(BANNER_TITLE)
                    .strong()
                    .color(BANNER_ACCENT);
                let status = egui::RichText::new(status).color(tone);
                let gap = ui.spacing().item_spacing.x;
                let stop_size = banner_button_size(ui, "Stop");
                let take_size = banner_button_size(ui, "Take control");
                let one_row = unwrapped_text_size(ui, title.clone(), egui::TextStyle::Body).x
                    + gap
                    + unwrapped_text_size(ui, status.clone(), egui::TextStyle::Body).x
                    + gap
                    + stop_size.x
                    + gap
                    + take_size.x
                    <= width;
                // Buttons are drawn at exactly their reserved size.
                let actions = |ui: &mut egui::Ui| {
                    let stop = ui.add_sized(stop_size, egui::Button::new("Stop")).clicked();
                    let takeover = ui
                        .add_sized(take_size, egui::Button::new("Take control"))
                        .clicked();
                    (stop, takeover)
                };
                (stop, takeover) = if one_row {
                    ui.horizontal(|ui| {
                        ui.label(title);
                        ui.label(status);
                        actions(ui)
                    })
                    .inner
                } else {
                    // Narrow: text wraps within the viewport, then Stop and
                    // Take control get their own row, in the same order.
                    ui.horizontal_wrapped(|ui| {
                        ui.label(title);
                        ui.label(status);
                    });
                    ui.horizontal(actions).inner
                };
            });
        if stop {
            // Record the GUI request on the external job's receipt (stop
            // reason evidence), then stop exactly as before.
            if let Some(mut bridge) = self.remote.take() {
                bridge.request_stop(self, "gui_stop");
                self.remote = Some(bridge);
            }
            self.controller.stop();
        }
        if takeover && let Some(mut bridge) = self.remote.take() {
            bridge.take_control(self);
            self.remote = Some(bridge);
        }
    }
    pub fn load_startup_profile(&mut self, settings: Settings, path: PathBuf) {
        self.settings = settings;
        self.config_path = path.display().to_string();
        self.hydrate();
        self.log.clear();
        self.note(format!("Loaded configuration: {}", self.config_path));
        if !self.demo_viewer {
            self.remember_config_path();
        }
    }
}
/// Size of `text` laid out on one line in `style` under the current style.
fn unwrapped_text_size(
    ui: &egui::Ui,
    text: impl Into<egui::WidgetText>,
    style: egui::TextStyle,
) -> egui::Vec2 {
    text.into()
        .into_galley(ui, Some(egui::TextWrapMode::Extend), f32::INFINITY, style)
        .size()
}
/// Size of a standard text button under the current style: unwrapped
/// Button-font text plus button padding, at least the interact height.
fn banner_button_size(ui: &egui::Ui, text: &str) -> egui::Vec2 {
    let text = unwrapped_text_size(ui, text, egui::TextStyle::Button);
    let padding = ui.spacing().button_padding;
    egui::vec2(
        text.x + 2. * padding.x,
        (text.y + 2. * padding.y).max(ui.spacing().interact_size.y),
    )
}
#[cfg(test)]
mod tests {
    use super::*;
    fn bridge() -> (tempfile::TempDir, Bridge) {
        let dir = tempfile::tempdir().unwrap();
        let server = Server::in_directory(dir.path().into()).unwrap();
        (dir, Bridge::new(server))
    }
    fn call(bridge: &mut Bridge, app: &mut App, body: &Value) -> Result<Value, String> {
        let mut body = body.clone();
        body["client_id"] = json!("10000000-0000-4000-8000-000000000001");
        bridge
            .handle(
                app,
                &json!({"action":"acquire","client_id":body["client_id"]}),
            )
            .map_err(|e| e.message)?;
        bridge.handle(app, &body).map_err(|e| e.message)
    }
    fn demo_app() -> App {
        let mut app = App::with_context(&egui::Context::default(), false);
        app.source_demo = true;
        app.plans[App::ix(Workflow::SignalMonitor)].n_points = 3;
        app.plans[App::ix(Workflow::SignalMonitor)].interval_s = 0.;
        app
    }
    fn finish(app: &mut App, bridge: &mut Bridge) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while bridge.active.is_some() {
            // Apply the existing overall deadline to the wait. A separate
            // two-second idle limit can fail during legitimate durable saves
            // even when the job completes within the five-second budget.
            let event = app
                .controller
                .events
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .unwrap_or_else(|error| {
                    panic!(
                        "timed out waiting for active remote completion: {error}; active={:?}, pending={}",
                        bridge.active,
                        app.controller.has_pending()
                    )
                });
            bridge.observe(&event);
            if matches!(event, Event::Finished(_)) {
                app.measurement_pending = false;
            }
            if let Event::State(snapshot) = event {
                app.apply_snapshot(*snapshot);
            }
            assert!(Instant::now() < deadline);
        }
    }
    const A: &str = "10000000-0000-4000-8000-000000000001";
    const B: &str = "20000000-0000-4000-8000-000000000002";
    fn long_demo(
        bridge: &mut Bridge,
        app: &mut App,
        policy: Value,
        output: &std::path::Path,
    ) -> String {
        let mut acquire = policy;
        acquire["action"] = json!("acquire");
        acquire["client_id"] = json!(A);
        bridge.handle(app, &acquire).unwrap();
        let mut plan = app.plans[0].clone();
        plan.n_points = 100;
        plan.interval_s = 1.;
        bridge
            .handle(
                app,
                &json!({"action":"start","client_id":A,"workflow":"signal_monitor","plan":plan,
            "request_id":uuid::Uuid::new_v4().to_string(),"output":output}),
            )
            .unwrap()["id"]
            .as_str()
            .unwrap()
            .into()
    }
    #[test]
    fn disconnect_policy_stops_on_server_expiry_without_a_python_request() {
        let (_dir, mut bridge) = bridge();
        let mut app = demo_app();
        let output = tempfile::tempdir().unwrap();
        let id = long_demo(
            &mut bridge,
            &mut app,
            json!({"stop_on_disconnect":true}),
            &output.path().join("expired.csv"),
        );
        bridge.owner.as_mut().unwrap().until = Instant::now() - Duration::from_secs(1);
        bridge.poll_policy(&app);
        assert_eq!(bridge.run(&id).unwrap()["stop_reason"], "disconnect");
        assert!(bridge.locked()); // No concurrent GUI edits before worker cleanup.
        finish(&mut app, &mut bridge);
        assert_eq!(bridge.run(&id).unwrap()["status"], "stopped");
        assert!(!bridge.locked());
    }
    #[test]
    fn continuation_default_and_python_error_policy_are_independent() {
        for (reason, error_policy, should_stop) in [
            ("disconnect", false, false),
            ("disconnect", true, false),
            ("python_error", false, false),
            ("python_error", true, true),
        ] {
            let (_dir, mut bridge) = bridge();
            let mut app = demo_app();
            let output = tempfile::tempdir().unwrap();
            let id = long_demo(
                &mut bridge,
                &mut app,
                json!({"stop_on_error":error_policy}),
                &output.path().join("policy.csv"),
            );
            bridge
                .handle(
                    &mut app,
                    &json!({"action":"release","client_id":A,"reason":reason}),
                )
                .unwrap();
            assert_eq!(bridge.run(&id).unwrap()["stop_requested"], should_stop);
            if !should_stop {
                bridge.request_stop(&app, "test_cleanup");
            }
            finish(&mut app, &mut bridge);
            assert!(!bridge.locked());
        }
    }
    fn common_release(bridge: &mut Bridge, app: &mut App, reason: &str) -> Value {
        let lease = bridge.owner.as_ref().unwrap().lease.clone();
        bridge
            .handle(
                app,
                &json!({"action":"release","_control_method":"release","client_id":A,
                    "lease":lease,"reason":reason}),
            )
            .unwrap()
    }
    #[test]
    fn common_release_reports_intentional_continuation_with_job_evidence() {
        let (_dir, mut bridge) = bridge();
        let mut app = demo_app();
        let output = tempfile::tempdir().unwrap();
        let id = long_demo(
            &mut bridge,
            &mut app,
            json!({}),
            &output.path().join("continue.csv"),
        );
        let lease = bridge.owner.as_ref().unwrap().lease.clone();
        let released = common_release(&mut bridge, &mut app, "disconnect");
        assert_eq!(released["released"], true);
        // Continuation needs no release cleanup; the job's own evidence stays.
        assert_eq!(released["continuing"], true);
        assert_eq!(released["stop_requested"], false);
        assert_eq!(released["cleanup"], "not_required");
        assert_eq!(released["job_id"], id);
        assert_eq!(released["job"]["job_id"], id);
        assert_eq!(released["job"]["terminal"], false);
        assert_eq!(released["job"]["cleanup"], "pending");
        assert_eq!(released["native"]["status"], "detached");
        // The job really continues and the GUI stays locked (unchanged policy).
        assert_eq!(bridge.run(&id).unwrap()["stop_requested"], false);
        assert!(bridge.locked());
        let receipt = bridge
            .handle(
                &mut app,
                &json!({"action":"control_result","_control_method":"result","run_id":id}),
            )
            .unwrap();
        assert_eq!(receipt["cleanup"], "pending");
        // The released lease cannot stop it; GUI Stop remains available.
        assert_eq!(
            bridge
                .handle(
                    &mut app,
                    &json!({"action":"stop","_control_method":"stop","client_id":A,
                        "lease":lease,"run_id":id}),
                )
                .unwrap_err()
                .code,
            "ownership_lost"
        );
        bridge.request_stop(&app, "gui_stop");
        finish(&mut app, &mut bridge);
        assert!(!bridge.locked());
        let receipt = bridge
            .handle(
                &mut app,
                &json!({"action":"control_result","_control_method":"result","run_id":id}),
            )
            .unwrap();
        assert_eq!(receipt["status"], "stopped");
        assert_eq!(receipt["cleanup"], "verified");
        assert_eq!(receipt["native"]["stop_reason"], "gui_stop");
    }
    #[test]
    fn common_release_that_stops_a_job_keeps_cleanup_pending() {
        for (policy, reason) in [
            (json!({"stop_on_disconnect":true}), "disconnect"),
            (json!({"stop_on_error":true}), "python_error"),
        ] {
            let (_dir, mut bridge) = bridge();
            let mut app = demo_app();
            let output = tempfile::tempdir().unwrap();
            let id = long_demo(
                &mut bridge,
                &mut app,
                policy,
                &output.path().join("stop.csv"),
            );
            let released = common_release(&mut bridge, &mut app, reason);
            assert_eq!(released["released"], true);
            assert_eq!(released["continuing"], false);
            assert_eq!(released["stop_requested"], true);
            assert_eq!(released["cleanup"], "pending");
            assert_eq!(released["job_id"], id);
            assert_eq!(released["job"]["cleanup"], "pending");
            assert_eq!(bridge.run(&id).unwrap()["stop_reason"], reason);
            finish(&mut app, &mut bridge);
            assert!(!bridge.locked());
        }
    }
    #[test]
    fn common_release_without_a_job_and_native_release_are_unchanged() {
        let (_dir, mut bridge) = bridge();
        let mut app = demo_app();
        bridge
            .handle(&mut app, &json!({"action":"acquire","client_id":A}))
            .unwrap();
        let released = common_release(&mut bridge, &mut app, "disconnect");
        assert_eq!(released["released"], true);
        assert_eq!(released["cleanup"], "verified");
        assert_eq!(released["continuing"], false);
        assert!(released.get("job_id").is_none());
        assert!(!bridge.locked());
        // Native (legacy GuiClient) release keeps its original control view.
        bridge
            .handle(&mut app, &json!({"action":"acquire","client_id":B}))
            .unwrap();
        let native = bridge
            .handle(&mut app, &json!({"action":"release","client_id":B}))
            .unwrap();
        assert_eq!(native["owned"], false);
        assert!(native.get("released").is_none());
        assert!(native.get("continuing").is_none());
    }
    #[test]
    fn banner_status_names_client_activity_and_release_state() {
        let owned = json!({"status":"python","label":"Notebook","active_run":{"kind":"start"}});
        let (text, tone) = banner_status(&owned, "Measuring 3/10");
        assert_eq!(text, "Notebook · Measuring 3/10 · GUI controls locked");
        assert_eq!(tone, BANNER_MUTED);
        let idle = json!({"status":"python","label":null,"active_run":null});
        assert_eq!(
            banner_status(&idle, "").0,
            "Python · Waiting for commands · GUI controls locked"
        );
        let finishing = json!({"status":"detached","label":"Python",
            "active_run":{"kind":"start","stop_requested":false}});
        let (text, tone) = banner_status(&finishing, "");
        assert_eq!(
            text,
            "Python released · finishing: Measuring · GUI locked until done"
        );
        assert_eq!(tone, BANNER_WARNING);
        let stopping = json!({"status":"detached","label":"Python",
            "active_run":{"kind":"move","stop_requested":true}});
        assert!(banner_status(&stopping, "").0.contains("stopping: Moving"));
    }
    /// Real `App` in a headless eframe harness with an active long Demo job
    /// owned by an external client. Uses the default-test fixture (temporary
    /// config paths, Demo source); no feature-gated sandbox is required.
    fn banner_harness(width: f32, dir: &std::path::Path) -> egui_kittest::Harness<'static, App> {
        let server = Server::in_directory(dir.into()).unwrap();
        let output = dir.join("banner.csv");
        let mut h = egui_kittest::Harness::builder()
            .with_size(egui::vec2(width, 900.))
            .build_eframe(|cc| {
                let mut app = App::with_context(&cc.egui_ctx, false);
                app.source_demo = true;
                app
            });
        h.run_steps(2);
        {
            let app = h.state_mut();
            let mut bridge = Bridge::new(server);
            long_demo(&mut bridge, app, json!({}), &output);
            app.remote = Some(bridge);
        }
        h.run_steps(2);
        h
    }
    /// The production `python_banner` alone, rendered for the same real `App`
    /// (test config, Demo source, real bridge with a long external Demo job)
    /// in a stateful harness. A full eframe harness now applies the App's
    /// minimum window size, so its viewport is not the requested width; this
    /// fixture keeps the banner at exactly `width`.
    fn narrow_banner_harness(
        width: f32,
        dir: &std::path::Path,
    ) -> egui_kittest::Harness<'static, App> {
        let server = Server::in_directory(dir.into()).unwrap();
        let output = dir.join("banner.csv");
        let mut app = App::with_context(&egui::Context::default(), false);
        app.source_demo = true;
        let mut bridge = Bridge::new(server);
        long_demo(&mut bridge, &mut app, json!({}), &output);
        app.remote = Some(bridge);
        let mut h = egui_kittest::Harness::builder()
            .with_size(egui::vec2(width, 900.))
            .build_ui_state(|ui, app: &mut App| app.python_banner(ui), app);
        // The harness owns its context: apply the same visuals and style
        // that `App::with_context` installs on the App's context.
        h.ctx.set_visuals(egui::Visuals::dark());
        crate::precision::configure(&h.ctx);
        h.run_steps(2);
        h
    }
    /// Topmost node whose label contains `label` (the banner is the top row;
    /// other "Stop" buttons sit below it).
    fn banner_rect(h: &egui_kittest::Harness<'_, App>, label: &str) -> egui::Rect {
        use egui_kittest::kittest::Queryable;
        h.query_all_by_label_contains(label)
            .map(|node| node.rect())
            .min_by(|a, b| a.top().total_cmp(&b.top()))
            .unwrap_or_else(|| panic!("missing {label}"))
    }
    fn click(h: &mut egui_kittest::Harness<'_, App>, pos: egui::Pos2) {
        h.event(egui::Event::PointerMoved(pos));
        for pressed in [true, false] {
            h.event(egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed,
                modifiers: Default::default(),
            });
            h.run_steps(1);
        }
        h.run_steps(1);
    }
    fn stop_banner_job(h: &mut egui_kittest::Harness<'_, App>) {
        let app = h.state_mut();
        if let Some(mut bridge) = app.remote.take() {
            if bridge.active.is_some() {
                bridge.request_stop(app, "test_cleanup");
                finish(app, &mut bridge);
            }
            app.remote = Some(bridge);
        }
    }
    #[test]
    fn banner_orders_external_control_status_stop_then_take_control() {
        let dir = tempfile::tempdir().unwrap();
        let mut h = banner_harness(1566., dir.path());
        let row = [
            banner_rect(&h, "External control"),
            banner_rect(&h, "GUI controls locked"),
            banner_rect(&h, "Stop"),
            banner_rect(&h, "Take control"),
        ];
        assert!(row.windows(2).all(|w| w[0].left() < w[1].left()), "{row:?}");
        assert!(
            row.iter()
                .all(|r| (r.center().y - row[0].center().y).abs() < 8.)
        );
        click(&mut h, row[2].center());
        let run = h
            .state()
            .remote
            .as_ref()
            .unwrap()
            .runs
            .back()
            .unwrap()
            .clone();
        assert_eq!(run["stop_requested"], true);
        assert_eq!(run["stop_reason"], "gui_stop");
        stop_banner_job(&mut h);
    }
    #[test]
    fn narrow_banner_keeps_stop_and_take_control_reachable() {
        let width = 420.;
        for target in ["Stop", "Take control"] {
            let dir = tempfile::tempdir().unwrap();
            let mut h = narrow_banner_harness(width, dir.path());
            assert_eq!(h.ctx.content_rect().width(), width);
            let status = banner_rect(&h, "External control");
            let button = banner_rect(&h, target);
            // Fully inside the window and still in the banner (not clipped
            // off the right edge or pushed below unrelated content).
            assert!(
                button.left() >= 0. && button.right() <= width,
                "{target}: {button:?}"
            );
            assert!(button.top() >= status.top(), "{target}: {button:?}");
            assert!(button.bottom() < 300., "{target}: {button:?}");
            click(&mut h, button.center());
            let app = h.state();
            if target == "Stop" {
                let run = app.remote.as_ref().unwrap().runs.back().unwrap().clone();
                assert_eq!(run["stop_reason"], "gui_stop");
            } else {
                let bridge = app.remote.as_ref().unwrap();
                assert!(
                    bridge.revoked.contains(A),
                    "Take control must revoke the client"
                );
            }
            stop_banner_job(&mut h);
        }
    }
    #[test]
    fn invalid_policy_never_acquires_or_changes_control() {
        let (_dir, mut bridge) = bridge();
        let mut app = demo_app();
        assert!(
            bridge
                .handle(
                    &mut app,
                    &json!({"action":"acquire","client_id":A,"stop_on_disconnect":"yes"})
                )
                .is_err()
        );
        assert!(!bridge.locked());
    }
    #[test]
    fn common_reacquire_requires_the_opaque_lease() {
        let (_dir, mut bridge) = bridge();
        let mut app = demo_app();
        let acquired = bridge
            .handle(
                &mut app,
                &json!({"action":"acquire","_control_method":"acquire","client_id":A}),
            )
            .unwrap();
        let mut missing = json!({"action":"acquire","_control_method":"acquire","client_id":A});
        assert_eq!(
            bridge.handle(&mut app, &missing).unwrap_err().code,
            "invalid_lease"
        );
        missing["lease"] = acquired["lease"].clone();
        assert!(bridge.handle(&mut app, &missing).is_ok());
    }
    #[test]
    fn common_start_and_result_are_canonical_receipts() {
        let (_dir, mut bridge) = bridge();
        let mut app = demo_app();
        let acquired = bridge
            .handle(
                &mut app,
                &json!({"action":"acquire","_control_method":"acquire","client_id":A}),
            )
            .unwrap();
        let output = tempfile::tempdir().unwrap();
        let request_id = uuid::Uuid::new_v4().to_string();
        let start = bridge
            .handle(
                &mut app,
                &json!({"action":"start","_control_method":"start","client_id":A,
                    "lease":acquired["lease"],"workflow":"signal_monitor",
                    "request_id":request_id,"output":output.path().join("demo.csv")}),
            )
            .unwrap();
        assert_eq!(start["terminal"], false);
        let id = start["job_id"].as_str().unwrap().to_owned();
        finish(&mut app, &mut bridge);
        let result = bridge
            .handle(
                &mut app,
                &json!({"action":"control_result","_control_method":"result","client_id":A,
                    "lease":acquired["lease"],"run_id":id}),
            )
            .unwrap();
        assert_eq!(result["job_id"], id);
        assert_eq!(result["terminal"], true);
        assert_eq!(result["cleanup"], "verified");
    }

    #[test]
    fn common_result_verifies_stopped_but_not_pending_or_failed_runs() {
        let (_dir, mut bridge) = bridge();
        let mut app = demo_app();
        // This case verifies interruption, not the scheduler's ability to beat
        // a zero-wait three-point acquisition on a busy CI runner. Keep a real
        // interruptible interval open until Stop; successful completion is not
        // an acceptable alternative outcome for this test.
        app.plans[App::ix(Workflow::SignalMonitor)].interval_s = 3600.;
        let acquired = bridge
            .handle(
                &mut app,
                &json!({"action":"acquire","_control_method":"acquire","client_id":A}),
            )
            .unwrap();
        let output = tempfile::tempdir().unwrap();
        let request_id = uuid::Uuid::new_v4().to_string();
        let start = bridge
            .handle(
                &mut app,
                &json!({"action":"start","_control_method":"start","client_id":A,
                    "lease":acquired["lease"],"workflow":"signal_monitor",
                    "request_id":request_id,"output":output.path().join("stopped.csv")}),
            )
            .unwrap();
        let id = start["job_id"].as_str().unwrap().to_owned();
        let pending = bridge
            .handle(
                &mut app,
                &json!({"action":"control_result","_control_method":"result","client_id":A,
                    "lease":acquired["lease"],"run_id":id}),
            )
            .unwrap();
        assert_eq!(pending["cleanup"], "pending");
        bridge.request_stop(&app, "test_cleanup");
        finish(&mut app, &mut bridge);
        let stopped = bridge
            .handle(
                &mut app,
                &json!({"action":"control_result","_control_method":"result","client_id":A,
                    "lease":acquired["lease"],"run_id":id}),
            )
            .unwrap();
        assert_eq!(stopped["status"], "stopped");
        assert_eq!(stopped["cleanup"], "verified");

        bridge
            .runs
            .push_back(json!({"id":"failed","kind":"start","status":"error"}));
        let failed = bridge
            .handle(
                &mut app,
                &json!({"action":"control_result","_control_method":"result","client_id":A,
                    "lease":acquired["lease"],"run_id":"failed"}),
            )
            .unwrap();
        assert_eq!(failed["cleanup"], "unknown");
    }

    #[test]
    fn common_duplicate_start_and_terminal_stop_keep_envelopes() {
        let (_dir, mut bridge) = bridge();
        let mut app = demo_app();
        let acquired = bridge
            .handle(
                &mut app,
                &json!({"action":"acquire","_control_method":"acquire","client_id":A}),
            )
            .unwrap();
        let output = tempfile::tempdir().unwrap();
        let request_id = uuid::Uuid::new_v4().to_string();
        let request = json!({"action":"start","_control_method":"start","client_id":A,
            "lease":acquired["lease"],"workflow":"signal_monitor",
            "request_id":request_id,"output":output.path().join("demo.csv")});
        let start = bridge.handle(&mut app, &request).unwrap();
        let mut changed = request.clone();
        changed["output"] = json!("different.csv");
        let conflict = bridge.handle(&mut app, &changed).unwrap_err();
        assert_eq!(conflict.code, "request_id_conflict");
        let duplicate = bridge.handle(&mut app, &request).unwrap();
        assert_eq!(duplicate["job_id"], start["job_id"]);
        assert_eq!(duplicate["terminal"], false);
        let id = start["job_id"].as_str().unwrap().to_owned();
        finish(&mut app, &mut bridge);
        let stop = bridge
            .handle(
                &mut app,
                &json!({"action":"stop","_control_method":"stop","client_id":A,
                    "lease":acquired["lease"],"run_id":id}),
            )
            .unwrap();
        assert_eq!(stop["requested"], false);
        assert_eq!(stop["job_id"], id);
        assert_eq!(stop["cleanup"], "verified");
        assert_eq!(stop["native"]["status"], "completed");
    }

    #[test]
    fn common_sdk_stop_with_job_id_targets_that_runs_terminal_receipt() {
        // Frames exactly as the shared Python SDK sends them: job_id, not run_id.
        let (_dir, mut bridge) = bridge();
        let mut app = demo_app();
        app.plans[App::ix(Workflow::SignalMonitor)].interval_s = 3600.;
        let acquired = bridge
            .handle(
                &mut app,
                &json!({"action":"acquire","_control_method":"acquire","client_id":A}),
            )
            .unwrap();
        let output = tempfile::tempdir().unwrap();
        let start = bridge
            .handle(
                &mut app,
                &json!({"action":"start","_control_method":"start","client_id":A,
                    "lease":acquired["lease"],"workflow":"signal_monitor",
                    "request_id":uuid::Uuid::new_v4().to_string(),
                    "output":output.path().join("sdk_stop.csv")}),
            )
            .unwrap();
        let id = start["job_id"].as_str().unwrap().to_owned();
        let sdk = |method: &str| {
            kohdalab_control_protocol::prepare(&json!({"method":method,"control_protocol":1,
                "client_id":A,"lease":acquired["lease"],"job_id":id,
                "request_id":uuid::Uuid::new_v4().to_string()}))
            .unwrap()
        };
        let stop = bridge.handle(&mut app, &sdk("control.stop")).unwrap();
        assert_eq!(stop["requested"], true);
        assert_eq!(stop["job_id"], id);
        assert_eq!(stop["cleanup"], "pending");
        finish(&mut app, &mut bridge);
        let receipt = bridge.handle(&mut app, &sdk("control.result")).unwrap();
        assert_eq!(receipt["job_id"], id);
        assert_eq!(receipt["terminal"], true);
        assert_eq!(receipt["status"], "stopped");
        assert_eq!(receipt["cleanup"], "verified");
        // A repeated SDK stop on the terminal job is idempotent, not a new stop.
        let again = bridge.handle(&mut app, &sdk("control.stop")).unwrap();
        assert_eq!(again["requested"], false);
        assert_eq!(again["cleanup"], "verified");
    }
    #[test]
    fn common_describe_advertises_existing_configuration_and_device_actions() {
        let (_dir, mut bridge) = bridge();
        let mut app = demo_app();
        let description = bridge
            .handle(
                &mut app,
                &json!({"action":"control_describe","_control_method":"describe"}),
            )
            .unwrap();
        for method in [
            "control.configure",
            "control.set_plan",
            "control.connect",
            "control.start",
            "control.alignment_layout",
            "control.set_alignment_layout",
            "control.alignment",
            "control.alignment_keepalive",
            "control.alignment_reverse",
        ] {
            assert!(
                description["methods"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|v| v == method)
            );
        }
    }

    #[test]
    fn alignment_api_rejects_demo_invalid_motion_and_stale_keepalive_without_io() {
        let (_dir, mut bridge) = bridge();
        let mut app = demo_app();
        let acquired = bridge
            .handle(
                &mut app,
                &json!({"action":"acquire","_control_method":"acquire","client_id":A}),
            )
            .unwrap();
        let lease = acquired["lease"].clone();
        let common = |motion| {
            json!({"action":"alignment","_control_method":"alignment","client_id":A,
                "lease":lease,"request_id":uuid::Uuid::new_v4().to_string(),
                "kind":"scanner","device_id":"scanner-1","motion":motion})
        };
        let invalid = bridge.handle(
            &mut app,
            &common(json!({"action":"step","axis":1,"amount":0.0,"unit":"physical"})),
        );
        assert!(invalid.is_err());
        let demo = bridge.handle(
            &mut app,
            &common(json!({"action":"step","axis":1,"amount":1.0,"unit":"physical"})),
        );
        assert!(demo.unwrap_err().message.contains("Demo mode"));
        let stale = bridge.handle(
            &mut app,
            &json!({"action":"alignment_keepalive","_control_method":"alignment_keepalive",
                "client_id":A,"lease":lease,"run_id":uuid::Uuid::new_v4().to_string()}),
        );
        assert_eq!(stale.unwrap_err().code, "unknown_run");
        assert!(!app.any_hardware_connected());
    }

    #[test]
    fn active_alignment_jog_stops_on_release_or_keepalive_expiry() {
        let (_dir, mut bridge) = bridge();
        let mut app = demo_app();
        bridge.active = Some("jog-1".into());
        bridge
            .runs
            .push_back(json!({"id":"jog-1","status":"running","kind":"alignment",
            "rows":0,"output":null,"error":null,"stop_requested":false,"stop_reason":null}));
        bridge.alignment_keepalive =
            Some(("jog-1".into(), Instant::now() - Duration::from_millis(1)));
        bridge.poll_policy(&app);
        assert_eq!(
            bridge.run("jog-1").unwrap()["stop_reason"],
            "alignment_keepalive_expired"
        );
        bridge.runs.back_mut().unwrap()["stop_requested"] = json!(false);
        bridge.active = Some("jog-1".into());
        bridge.alignment_keepalive =
            Some(("jog-1".into(), Instant::now() + Duration::from_secs(1)));
        bridge.owner = Some(Owner {
            id: A.into(),
            lease: "lease".into(),
            label: "Python".into(),
            until: Instant::now() + Duration::from_secs(1),
            released: false,
            policy: StopPolicy::default(),
        });
        let result = bridge.handle(
            &mut app,
            &json!({"action":"release","client_id":A,"reason":"disconnect"}),
        );
        assert!(result.is_ok());
        assert_eq!(
            bridge.run("jog-1").unwrap()["stop_reason"],
            "alignment_owner_released"
        );
        assert!(bridge.alignment_keepalive.is_none());
    }

    #[test]
    fn alignment_jog_ownership_duplicate_stop_and_terminal_guards_never_revive_it() {
        let (_dir, mut bridge) = bridge();
        let mut app = demo_app();
        let acquired = bridge
            .handle(
                &mut app,
                &json!({"action":"acquire","_control_method":"acquire","client_id":A}),
            )
            .unwrap();
        let lease = acquired["lease"].clone();
        let id = uuid::Uuid::new_v4().to_string();
        bridge.active = Some(id.clone());
        bridge
            .runs
            .push_back(json!({"id":id,"status":"running","kind":"alignment",
            "rows":0,"output":null,"error":null,"stop_requested":false,"stop_reason":null}));
        let until = Instant::now() + Duration::from_secs(1);
        bridge.alignment_keepalive = Some((id.clone(), until));

        let wrong_owner = bridge.handle(
            &mut app,
            &json!({"action":"alignment_keepalive","_control_method":"alignment_keepalive",
                "client_id":B,"lease":lease,"run_id":id}),
        );
        assert_eq!(wrong_owner.unwrap_err().code, "ownership_lost");
        assert_eq!(bridge.alignment_keepalive.as_ref().unwrap().1, until);

        // Duplicate IDs are resolved before command parsing/enqueueing, so a
        // repeated Jog cannot extend the physical hold lease.
        let jog = json!({"action":"alignment","_control_method":"alignment","client_id":A,
            "lease":lease,"request_id":id,"kind":"scanner","device_id":"scanner-1",
            "motion":{"action":"jog","axis":1,"amount":1.0,"unit":"physical"}});
        bridge
            .requests
            .insert(id.clone(), Bridge::request_content(&jog));
        let mut changed = jog.clone();
        changed["motion"]["amount"] = json!(-1.0);
        assert_eq!(
            bridge.handle(&mut app, &changed).unwrap_err().code,
            "request_id_conflict"
        );
        let duplicate = bridge.handle(&mut app, &jog).unwrap();
        assert_eq!(duplicate["job_id"], id);
        assert_eq!(bridge.alignment_keepalive.as_ref().unwrap().1, until);
        assert!(!app.controller.has_pending());

        bridge
            .handle(
                &mut app,
                &json!({"action":"stop","_control_method":"stop","client_id":A,
                    "lease":lease,"run_id":id}),
            )
            .unwrap();
        assert!(bridge.alignment_keepalive.is_none());
        assert_eq!(bridge.run(&id).unwrap()["stop_reason"], "requested");
        let stopped_keepalive = bridge.handle(
            &mut app,
            &json!({"action":"alignment_keepalive","_control_method":"alignment_keepalive",
                "client_id":A,"lease":lease,"run_id":id}),
        );
        assert_eq!(stopped_keepalive.unwrap_err().code, "unknown_run");

        bridge.active = None;
        bridge.runs.back_mut().unwrap()["status"] = json!("completed");
        let terminal_keepalive = bridge.handle(
            &mut app,
            &json!({"action":"alignment_keepalive","_control_method":"alignment_keepalive",
                "client_id":A,"lease":lease,"run_id":id}),
        );
        assert_eq!(terminal_keepalive.unwrap_err().code, "unknown_run");
        assert!(!app.controller.has_pending());
    }

    #[test]
    fn hardware_alignment_validation_and_layout_replacement_are_atomic_without_io() {
        let (_dir, mut bridge) = bridge();
        let mut app = demo_app();
        app.source_demo = false;
        app.snapshot.registered_devices = vec![engine::DeviceState {
            id: "scanner-1".into(),
            kind: "scanner".into(),
            connected: [false, true, false],
            position: trkr_motion::Position::default(),
            delay_calibration: None,
            phase: "Ready".into(),
        }];
        let acquired = bridge
            .handle(
                &mut app,
                &json!({"action":"acquire","_control_method":"acquire","client_id":A}),
            )
            .unwrap();
        let lease = acquired["lease"].clone();
        let request = |kind: Value, device_id: &str, axis: usize| {
            json!({"action":"alignment","_control_method":"alignment","client_id":A,
                "lease":lease,"request_id":uuid::Uuid::new_v4().to_string(),
                "kind":kind,"device_id":device_id,
                "motion":{"action":"step","axis":axis,"amount":1.0,"unit":"physical"}})
        };
        assert!(
            bridge
                .handle(&mut app, &request(json!("not_a_kind"), "scanner-1", 1))
                .is_err()
        );
        assert!(
            bridge
                .handle(&mut app, &request(json!("scanner"), "missing", 1))
                .unwrap_err()
                .message
                .contains("Unknown alignment device")
        );
        assert!(
            bridge
                .handle(&mut app, &request(json!("scanner"), "scanner-1", 0))
                .unwrap_err()
                .message
                .contains("Scanner alignment axis")
        );
        assert!(
            bridge
                .handle(&mut app, &request(json!("scanner"), "scanner-1", 2))
                .unwrap_err()
                .message
                .contains("Connect this alignment axis")
        );
        assert!(!app.controller.has_pending());

        let original = app.settings.raw.clone();
        let invalid_layout = json!({"delays":[],"scanners":[{
            "id":"scanner-panel-1","device_id":"missing","unit":"physical","step":1.0
        }]});
        let rejected = bridge.handle(
            &mut app,
            &json!({"action":"set_alignment_layout","_control_method":"set_alignment_layout",
                "client_id":A,"lease":lease,"layout":invalid_layout}),
        );
        assert!(rejected.is_err());
        assert_eq!(app.settings.raw, original);
        assert!(!app.controller.has_pending());
    }
    #[test]
    fn selecting_inventory_devices_is_correlated_and_never_opens_hardware() {
        let (_dir, mut bridge) = bridge();
        let mut app = demo_app();
        let original = app.inventory.selected.clone();
        let mut scanner = app.inventory.scanners[0].clone();
        scanner.id = "scanner-2".into();
        scanner.name = "Second scanner".into();
        scanner.zero_um = [21., -3.];
        for axis in [&mut scanner.x, &mut scanner.y].into_iter().flatten() {
            axis.port = "NOT_A_REAL_SERIAL_PORT".into();
        }
        app.inventory.scanners.push(scanner);
        app.inventory
            .project_selected(&mut app.settings.raw)
            .unwrap();
        let request = json!({"action":"select_devices", "workflow":"srkr", "scanner":"scanner-2",
            "request_id":uuid::Uuid::new_v4().to_string()});
        let receipt = call(&mut bridge, &mut app, &request).unwrap();
        finish(&mut app, &mut bridge);
        let result = bridge.run(receipt["id"].as_str().unwrap()).unwrap();
        assert_eq!(result["status"], "completed");
        assert_eq!(app.inventory.selected.scanner, "scanner-2");
        assert_eq!(app.inventory.selected.delay, original.delay);
        assert_eq!(app.inventory.selected.lockin, original.lockin);
        assert_eq!(app.plan().zero[1..], [21., -3.]);
        assert_eq!(
            app.settings
                .workflow_device_ids(Workflow::Srkr)
                .unwrap()
                .scanner,
            "scanner-2"
        );
        assert_eq!(
            app.settings
                .workflow_device_ids(Workflow::SignalMonitor)
                .unwrap()
                .scanner,
            original.scanner
        );
        assert!(!app.any_hardware_connected());
        assert_eq!(call(&mut bridge, &mut app, &request).unwrap(), result);
        assert!(
            call(
                &mut bridge,
                &mut app,
                &json!({"action":"select_devices", "scanner":"missing",
            "request_id":uuid::Uuid::new_v4().to_string()})
            )
            .is_err()
        );
        assert_eq!(app.inventory.selected.scanner, "scanner-2");
    }

    #[test]
    fn startup_profile_reports_the_explicit_file_instead_of_the_default() {
        let mut app = demo_app();
        app.load_startup_profile(Settings::default(), PathBuf::from("selected-profile.json"));
        assert_eq!(app.config_path, "selected-profile.json");
        assert_eq!(app.log.len(), 1);
        assert_eq!(app.status, "Loaded configuration: selected-profile.json");
    }
    #[test]
    fn unavailable_api_keeps_normal_gui_usable() {
        let mut app = demo_app();
        app.enable_remote(Err("read-only profile directory".into()));
        assert!(!app.python_locked());
        assert!(app.remote.is_none());
        assert!(app.status.contains("Python API unavailable"));
        assert!(!app.snapshot.running);
    }
    #[test]
    fn exclusive_lease_expires_and_gui_takeover_cannot_be_undone_by_heartbeat() {
        let (_dir, mut bridge) = bridge();
        let mut app = demo_app();
        bridge
            .handle(&mut app, &json!({"action":"acquire","client_id":A}))
            .unwrap();
        assert!(bridge.locked());
        assert!(
            bridge
                .handle(&mut app, &json!({"action":"acquire","client_id":B}))
                .is_err()
        );
        assert!(
            bridge
                .handle(
                    &mut app,
                    &json!({"action":"set_output","client_id":B,"filename":"other"})
                )
                .is_err()
        );
        bridge.owner.as_mut().unwrap().until = Instant::now() - Duration::from_secs(1);
        bridge.tick();
        assert!(!bridge.locked());
        bridge
            .handle(&mut app, &json!({"action":"acquire","client_id":B}))
            .unwrap();
        bridge.take_control(&app);
        assert!(!bridge.locked());
        assert!(
            bridge
                .handle(&mut app, &json!({"action":"heartbeat","client_id":B}))
                .is_err()
        );
        assert!(
            bridge
                .handle(&mut app, &json!({"action":"acquire","client_id":B}))
                .is_err()
        );
    }
    #[test]
    fn release_during_measurement_keeps_gui_locked_until_correlated_completion() {
        let (_dir, mut bridge) = bridge();
        let mut app = demo_app();
        let dir = tempfile::tempdir().unwrap();
        let receipt=call(&mut bridge,&mut app,&json!({"action":"start","request_id":uuid::Uuid::new_v4().to_string(),"output":dir.path().join("release.csv")})).unwrap();
        bridge
            .handle(&mut app, &json!({"action":"release","client_id":A}))
            .unwrap();
        assert!(bridge.locked());
        assert_eq!(bridge.control()["status"], "detached");
        bridge.observe(&Event::RemoteFinished {
            id: "not-this-operation".into(),
            error_code: None,
            phase: "Complete".into(),
            result: Ok((99, None)),
        });
        assert!(bridge.active.is_some());
        finish(&mut app, &mut bridge);
        assert!(!bridge.locked());
        assert_eq!(
            bridge.run(receipt["id"].as_str().unwrap()).unwrap()["status"],
            "completed"
        );
    }
    #[test]
    fn configuration_output_and_nonmeasurement_operations_share_the_gui() {
        let (_dir, mut bridge) = bridge();
        let mut app = demo_app();
        let dir = tempfile::tempdir().unwrap();
        let output=call(&mut bridge,&mut app,&json!({"action":"set_output","workflow":"srkr","dir":dir.path(),"filename":"field_1T.csv","auto_timestamp_suffix":false})).unwrap();
        assert_eq!(output["filename"], "field_1T");
        assert_eq!(app.outputs[2].filename, "field_1T");
        assert_eq!(
            app.measurement_output_for(Workflow::Srkr)
                .unwrap()
                .file_name()
                .unwrap(),
            "demo_field_1T.csv"
        );
        app.snapshot.devices = [true, false, false, false];
        assert!(
            call(
                &mut bridge,
                &mut app,
                &json!({"action":"configure","source":"hardware"})
            )
            .is_err()
        );
        assert!(app.source_demo);
        app.snapshot.devices = [false; 4];
        let mut plan = app.plans[2].clone();
        plan.fast_range = Range {
            min: -2.,
            max: 2.,
            step: 1.,
        };
        plan.zero = [2., 3., 4.];
        call(
            &mut bridge,
            &mut app,
            &json!({"action":"set_plan","plan":plan}),
        )
        .unwrap();
        let view = bridge
            .handle(&mut app, &json!({"action":"config"}))
            .unwrap();
        assert_eq!(
            view["profile"]["measurements"]["srkr"]["output"]["filename"],
            "field_1T"
        );
        assert_eq!(app.workflow, Workflow::SignalMonitor);
        assert_eq!(app.plans[4].zero, [2., 3., 4.]);
        let read = call(
            &mut bridge,
            &mut app,
            &json!({"action":"read","request_id":uuid::Uuid::new_v4().to_string()}),
        )
        .unwrap();
        finish(&mut app, &mut bridge);
        let completed = bridge.run(read["id"].as_str().unwrap()).unwrap();
        assert_eq!(completed["status"], "completed");
        assert_eq!(completed["kind"], "read");
        let bad=call(&mut bridge,&mut app,&json!({"action":"set_lockin","request_id":uuid::Uuid::new_v4().to_string(),"setting":"Sensitivity","value":1.})).unwrap();
        finish(&mut app, &mut bridge);
        assert_eq!(
            bridge.run(bad["id"].as_str().unwrap()).unwrap()["status"],
            "error"
        );
        let original = app.settings.raw.clone();
        assert!(
            call(
                &mut bridge,
                &mut app,
                &json!({"action":"configure","profile":{"bad":"profile"}})
            )
            .is_err()
        );
        assert_eq!(app.settings.raw, original);
        // A GUI draft is read from memory, not from its on-disk profile.
        app.plans[2].interval_s = 0.321;
        assert_eq!(
            bridge
                .handle(&mut app, &json!({"action":"config"}))
                .unwrap()["profile"]["measurements"]["srkr"]["wait_s"],
            json!(0.321)
        );
    }
    #[test]
    fn cross_workflow_plan_updates_shared_coordinates_and_saved_profile() {
        let (_dir, mut bridge) = bridge();
        let mut app = demo_app();
        let dir = tempfile::tempdir().unwrap();
        let mut plan = app.plans[App::ix(Workflow::Srkr)].clone();
        plan.zero = [12., 34., 56.];
        plan.theta_deg = 42.;
        plan.interval_s = 0.;
        plan.fast_range = Range {
            min: 0.,
            max: 1.,
            step: 1.,
        };
        call(&mut bridge, &mut app, &json!({"action":"start","request_id":uuid::Uuid::new_v4().to_string(),"workflow":"srkr","plan":plan,"output":dir.path().join("srkr.csv")})).unwrap();
        finish(&mut app, &mut bridge);
        for workflow in Workflow::ALL {
            let view = call(
                &mut bridge,
                &mut app,
                &json!({"action":"plan","workflow":workflow.key()}),
            )
            .unwrap();
            assert_eq!(view["plan"]["zero"], json!(plan.zero));
            assert_eq!(view["plan"]["theta_deg"], json!(42.));
        }
        app.sync_all_plans().unwrap();
        let profile = dir.path().join("profile.json");
        app.settings.save(&profile).unwrap();
        let saved = Settings::load(&profile).unwrap();
        assert_eq!(saved.plan(Workflow::Strkr).unwrap().zero, plan.zero);
        assert_eq!(saved.plan(Workflow::Strkr).unwrap().theta_deg, 42.);
        // A second workflow without an explicit plan uses the same coordinates.
        call(&mut bridge, &mut app, &json!({"action":"start","request_id":uuid::Uuid::new_v4().to_string(),"workflow":"signal_monitor","output":dir.path().join("monitor.csv")})).unwrap();
        assert_eq!(app.plan().zero, plan.zero);
        finish(&mut app, &mut bridge);
    }
    #[test]
    fn expired_start_never_executes_and_manual_job_blocks_external_start() {
        let (_dir, mut bridge) = bridge();
        let mut app = demo_app();
        let (reply, receive) = std::sync::mpsc::sync_channel(1);
        bridge.dispatch(
            &mut app,
            crate::remote::Request {
                body: json!({"action":"start","request_id":uuid::Uuid::new_v4().to_string()}),
                deadline: Instant::now() - Duration::from_secs(1),
                reply,
            },
        );
        assert_eq!(receive.recv().unwrap()["ok"], false);
        assert!(!app.snapshot.running);
        assert!(bridge.runs.is_empty());
        // Final State can arrive before the preceding GUI job's Finished.
        // Do not associate that old Finished event with a newly started API job.
        app.snapshot.running = false;
        app.measurement_pending = true;
        assert!(
            call(
                &mut bridge,
                &mut app,
                &json!({"action":"start","request_id":uuid::Uuid::new_v4().to_string()})
            )
            .unwrap_err()
            .contains("busy")
        );
    }
    #[test]
    fn external_start_uses_normal_gui_event_and_plot_updates() {
        let (_dir, mut bridge) = bridge();
        let mut app = demo_app();
        let dir = tempfile::tempdir().unwrap();
        let receipt = call(&mut bridge, &mut app, &json!({"action":"start","request_id":uuid::Uuid::new_v4().to_string(),"output":dir.path().join("plot.csv")})).unwrap();
        app.remote = Some(bridge);
        let deadline = Instant::now() + Duration::from_secs(5);
        while app.remote.as_ref().unwrap().active.is_some() {
            app.receive();
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(app.trace.len(), 3);
        assert_eq!(app.scan_progress[0], (3, 3));
        assert!(!app.snapshot.running);
        let mut bridge = app.remote.take().unwrap();
        assert_eq!(
            bridge.run(receipt["id"].as_str().unwrap()).unwrap()["rows"],
            3
        );
        bridge.runs.clear();
        assert!(
            call(
                &mut bridge,
                &mut app,
                &json!({"action":"start","request_id":receipt["id"]})
            )
            .unwrap_err()
            .contains("cannot be reused")
        );
    }
    #[test]
    fn starts_one_gui_job_and_records_completion_without_restarting_retries() {
        let (_dir, mut bridge) = bridge();
        let mut app = demo_app();
        let output_dir = tempfile::tempdir().unwrap();
        let output = output_dir.path().join("field_0.5T.csv");
        let request =
            json!({"action":"start","request_id":uuid::Uuid::new_v4().to_string(),"output":output});
        let receipt = call(&mut bridge, &mut app, &request).unwrap();
        assert!(app.snapshot.running);
        assert_eq!(call(&mut bridge, &mut app, &request).unwrap(), receipt);
        let other = json!({"action":"start","request_id":uuid::Uuid::new_v4().to_string()});
        assert!(
            call(&mut bridge, &mut app, &other)
                .unwrap_err()
                .contains("busy")
        );
        finish(&mut app, &mut bridge);
        let result = bridge.run(receipt["id"].as_str().unwrap()).unwrap();
        assert_eq!(result["status"], "completed");
        assert_eq!(result["rows"], 3);
        assert!(output.exists());
        assert!(output.with_extension("run.json").exists());
        assert_eq!(call(&mut bridge, &mut app, &request).unwrap(), result);
        assert!(!app.snapshot.running);
    }
    #[test]
    fn stop_and_failed_output_are_reported_without_affecting_another_run() {
        let (_dir, mut bridge) = bridge();
        let mut app = demo_app();
        app.plans[0].n_points = 100;
        app.plans[0].interval_s = 1.;
        let dir = tempfile::tempdir().unwrap();
        let receipt = call(&mut bridge, &mut app, &json!({"action":"start","request_id":uuid::Uuid::new_v4().to_string(),"output":dir.path().join("stop.csv")})).unwrap();
        assert!(
            call(
                &mut bridge,
                &mut app,
                &json!({"action":"stop","run_id":"wrong"})
            )
            .is_err()
        );
        // The GUI Stop button uses the same cancellation token.
        app.controller.stop();
        finish(&mut app, &mut bridge);
        assert_eq!(
            bridge.run(receipt["id"].as_str().unwrap()).unwrap()["status"],
            "stopped"
        );
        assert_eq!(
            call(
                &mut bridge,
                &mut app,
                &json!({"action":"stop","run_id":receipt["id"]})
            )
            .unwrap()["status"],
            "stopped"
        );
        let read = call(
            &mut bridge,
            &mut app,
            &json!({"action":"read","request_id":uuid::Uuid::new_v4().to_string()}),
        )
        .unwrap();
        finish(&mut app, &mut bridge);
        assert_eq!(
            bridge.run(read["id"].as_str().unwrap()).unwrap()["status"],
            "completed"
        );

        let output = dir.path().join("existing.csv");
        std::fs::write(&output, "preserve").unwrap();
        let failed = call(&mut bridge, &mut app, &json!({"action":"start","request_id":uuid::Uuid::new_v4().to_string(),"output":output})).unwrap();
        finish(&mut app, &mut bridge);
        assert_eq!(
            bridge.run(failed["id"].as_str().unwrap()).unwrap()["status"],
            "error"
        );
        assert_eq!(
            bridge.run(failed["id"].as_str().unwrap()).unwrap()["error_code"],
            "save_failed"
        );
        assert_eq!(std::fs::read_to_string(output).unwrap(), "preserve");
    }
    #[test]
    fn invalid_plan_and_unconnected_hardware_do_not_start_or_change_gui() {
        let (_dir, mut bridge) = bridge();
        let mut app = demo_app();
        let mut plan = app.plans[0].clone();
        plan.n_points = 0;
        let request =
            json!({"action":"start","request_id":uuid::Uuid::new_v4().to_string(),"plan":plan});
        assert!(call(&mut bridge, &mut app, &request).is_err());
        assert!(!app.snapshot.running);
        assert_eq!(app.plans[0].n_points, 3);
        app.source_demo = false;
        let request = json!({"action":"start","request_id":uuid::Uuid::new_v4().to_string()});
        assert!(
            call(&mut bridge, &mut app, &request)
                .unwrap_err()
                .contains("Connect")
        );
        assert!(!app.snapshot.running);
    }
}
