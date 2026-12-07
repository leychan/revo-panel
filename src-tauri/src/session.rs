//! 硬件会话属于应用，而非某个 WebView。所有事件、重试和回执在同一线程串行处理。
use crate::{
    catalog, send_hardware, session_telemetry, start_hardware, Hardware, Service, WorkerEvent,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    fs,
    path::PathBuf,
    sync::{mpsc, Mutex},
    thread,
    time::{Duration, Instant},
};
use tauri::{App, AppHandle, Emitter, Manager, State};

#[derive(Clone, Serialize)]
pub struct Snapshot {
    revision: u64,
    state: Value,
}

#[derive(Clone, Deserialize, Serialize)]
pub struct Preferences {
    turbo: bool,
    chassis: Value,
}

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum Intent {
    SetTurboPolicy { enabled: bool },
    ConnectLighting,
    ReadLighting,
    SetKeyboard { changes: Value },
    SetChassis { zone: String, changes: Value },
    SelectCooler { path: String },
    FindCooler { scan: bool },
    ToggleCooler,
    SetPump { mode: String, duty: u8 },
    SetFan { duty: u8 },
    SetCoolerLight { zone: String, changes: Value },
}

impl Intent {
    fn validate(&self) -> Result<(), String> {
        let valid_effect = |changes: &Value| {
            changes.as_object().is_some_and(|values| {
                values.iter().all(|(key, value)| match key.as_str() {
                    "brightness" => value.as_u64().is_some_and(|v| v <= 100),
                    "speed" => value.as_u64().is_some_and(|v| (1..=10).contains(&v)),
                    "direction" => value.as_u64().is_some_and(|v| (1..=4).contains(&v)),
                    "color" => value.as_str().is_some_and(|v| crate::linux::rgb(v).is_ok()),
                    "name" => value.is_string(),
                    _ => false,
                })
            })
        };
        let valid = match self {
            Self::SetKeyboard { changes } => valid_effect(changes),
            Self::SetChassis { zone, changes } => {
                matches!(zone.as_str(), "front" | "logo" | "rear") && valid_effect(changes)
            }
            Self::SetCoolerLight { zone, changes } => {
                matches!(zone.as_str(), "tank" | "radiator")
                    && changes.as_object().is_some_and(|values| {
                        values.iter().all(|(key, value)| match key.as_str() {
                            "mode" => value.is_string(),
                            "color" => value.as_str().is_some_and(|v| crate::linux::rgb(v).is_ok()),
                            _ => false,
                        })
                    })
            }
            Self::SetPump { duty, .. } | Self::SetFan { duty } => *duty <= 100,
            _ => true,
        };
        if valid {
            Ok(())
        } else {
            Err("无效的硬件设置".into())
        }
    }
}

enum Message {
    Wake,
    Action(Intent),
    Worker(WorkerEvent),
    Attach(Option<Preferences>, mpsc::Sender<Result<Snapshot, String>>),
    Shutdown,
}

pub struct Session {
    tx: mpsc::Sender<Message>,
    snapshot: Mutex<Snapshot>,
}

#[derive(Default)]
struct Queue {
    active: Option<Value>,
    staged: Vec<(String, Value)>,
    due: Option<Instant>,
}

impl Queue {
    fn schedule(&mut self, key: &str, request: Value) {
        if let Some((_, old)) = self.staged.iter_mut().find(|(name, _)| name == key) {
            *old = request;
        } else {
            self.staged.push((key.into(), request));
        }
        self.due = Some(Instant::now() + Duration::from_millis(180));
    }

    fn contains(&self, key: &str) -> bool {
        self.staged.iter().any(|(name, _)| name == key)
    }

    fn next(&mut self, now: Instant) -> Option<Value> {
        if self.active.is_some() || self.due.is_some_and(|due| due > now) {
            return None;
        }
        self.due = None;
        if self.staged.is_empty() {
            None
        } else {
            Some(self.staged.remove(0).1)
        }
    }

    fn idle(&self) -> bool {
        self.active.is_none() && self.staged.is_empty()
    }
}

fn effect(brightness: u8) -> Value {
    json!({"brightness": brightness, "color": "#32D4FF", "direction": 1, "speed": 5, "name": "static"})
}

fn initial_state() -> Value {
    json!({
        "catalog": catalog::snapshot(),
        "turbo": {"stage": "idle", "busy": false, "actual": null, "preferred": false, "feedback": ""},
        "lighting": {"stage": "idle", "feedback": "正在识别灯控设备", "busy": false, "actual": null,
            "keyboard": effect(25), "probe": {"zones": [], "status": "pending"},
            "chassis": {"front": effect(60), "logo": effect(60), "rear": effect(60)}, "zoneFeedback": {}},
        "cooler": {"connected": false, "automatic": true, "pending": null, "feedback": "正在查找水冷箱",
            "devices": {}, "selected": "", "connectedName": "", "firmware": "", "meter": null,
            "pump": "7v", "pumpDuty": 45, "fanDuty": 60,
            "lights": {"tank": {"mode": "static", "color": "#32D4FF"}, "radiator": {"mode": "static", "color": "#32D4FF"}},
            "coolingSent": "", "lightsSent": ""}
    })
}

fn merge(target: &mut Value, patch: Value) {
    target
        .as_object_mut()
        .unwrap()
        .extend(patch.as_object().unwrap().clone());
}

fn validate_preferences(preferences: &Preferences) -> Result<(), String> {
    let chassis = preferences.chassis.as_object().ok_or("无效的灯光偏好")?;
    for (zone, value) in chassis {
        if !matches!(zone.as_str(), "front" | "logo" | "rear")
            || !value["name"].is_string()
            || !value["brightness"].as_u64().is_some_and(|v| v <= 100)
            || !value["speed"]
                .as_u64()
                .is_some_and(|v| (1..=10).contains(&v))
            || !value["color"]
                .as_str()
                .is_some_and(|v| crate::linux::rgb(v).is_ok())
        {
            return Err("无效的灯光偏好".into());
        }
    }
    Ok(())
}

fn save_preferences(path: &PathBuf, preferences: &Preferences) -> Result<(), String> {
    validate_preferences(preferences)?;
    fs::create_dir_all(path.parent().unwrap()).map_err(|e| e.to_string())?;
    let temporary = path.with_extension("tmp");
    fs::write(
        &temporary,
        serde_json::to_vec(preferences).map_err(|e| e.to_string())?,
    )
    .map_err(|e| e.to_string())?;
    fs::rename(temporary, path).map_err(|e| e.to_string())
}

fn migrate_preferences(
    path: &PathBuf,
    current: &mut Option<Preferences>,
    legacy: Option<Preferences>,
) -> Result<bool, String> {
    if current.is_some() {
        return Ok(false);
    }
    let preferences = legacy.ok_or("无法读取旧版硬件偏好，请检查浏览器存储权限")?;
    save_preferences(path, &preferences)?;
    *current = Some(preferences);
    Ok(true)
}

struct Controller {
    app: AppHandle,
    state: Value,
    revision: u64,
    preferences: Option<Preferences>,
    path: PathBuf,
    light: Queue,
    cooler: Queue,
    preferred_cooler: String,
    retry: Option<Instant>,
    discover: Instant,
    lighting_supported: bool,
    lighting_attempted: bool,
    turbo_attempted: bool,
    closing: bool,
}

impl Controller {
    fn patch(&mut self, service: &str, patch: Value) {
        merge(&mut self.state[service], patch);
    }

    fn publish(&mut self) -> Snapshot {
        self.revision += 1;
        let snapshot = Snapshot {
            revision: self.revision,
            state: self.state.clone(),
        };
        // 快照与事件用同一版本号。先订阅再读取的页面可丢弃晚到的旧版本。
        *self.app.state::<Session>().snapshot.lock().unwrap() = snapshot.clone();
        let _ = self.app.emit("session-state", &snapshot);
        snapshot
    }

    fn load_preferences(&mut self) {
        if let Some(preferences) = &self.preferences {
            self.state["turbo"]["preferred"] = json!(preferences.turbo);
            for (zone, settings) in preferences.chassis.as_object().unwrap() {
                self.state["lighting"]["chassis"][zone] = settings.clone();
                self.state["lighting"]["zoneFeedback"][zone] = json!("上次由 RevoPanel 发送");
            }
        }
    }

    fn persist(&mut self) {
        if let Some(preferences) = &self.preferences {
            if let Err(error) = save_preferences(&self.path, preferences) {
                self.patch("lighting", json!({"feedback": error}));
                self.patch("turbo", json!({"feedback": error}));
            }
        }
    }

    fn start(&mut self, service: Service, elevate: bool) {
        if let Err(error) = start_hardware(
            self.app.clone(),
            &self.app.state::<Hardware>(),
            service,
            elevate,
        ) {
            match service {
                Service::Lighting => {
                    self.patch("lighting", json!({"stage": "idle", "feedback": error}))
                }
                Service::Turbo => self.patch(
                    "turbo",
                    json!({"stage": "idle", "busy": false, "feedback": error}),
                ),
                Service::Cooler => {
                    self.patch("cooler", json!({"pending": null}));
                    self.retry(error, 30);
                }
            }
        }
    }

    fn send(&mut self, service: Service, request: Value) {
        match service {
            Service::Lighting => {
                self.light.active = Some(request.clone());
                self.patch("lighting", json!({"busy": true}));
            }
            Service::Cooler => {
                self.retry = None;
                self.cooler.active = Some(request.clone());
                let feedback = match request["action"].as_str().unwrap() {
                    "list" => "正在查找水冷箱",
                    "scan" => "正在扫描附近的水冷箱",
                    "connect" => "正在连接水冷箱",
                    _ => "正在发送水冷箱请求",
                };
                self.patch(
                    "cooler",
                    json!({"pending": request["action"], "feedback": feedback}),
                );
            }
            Service::Turbo => {}
        }
        let result = send_hardware(&self.app.state::<Hardware>(), service, request);
        if let Err(error) = result {
            self.receive(WorkerEvent {
                service,
                kind: "message",
                data: json!({"event": "error", "error": error}),
            });
        }
    }

    fn retry(&mut self, detail: String, seconds: u64) {
        let retry = self.state["cooler"]["automatic"] == true
            && self.state["cooler"]["connected"] != true
            && !self.closing;
        self.retry = retry.then(|| Instant::now() + Duration::from_secs(seconds));
        let feedback = if retry {
            json!({"key": "{message} · 将自动重试", "values": {"message": {"key": detail}}})
        } else {
            json!(detail)
        };
        self.patch("cooler", json!({"feedback": feedback}));
    }

    fn find_cooler(&mut self, scan: bool) {
        if self.closing
            || !self.state["cooler"]["pending"].is_null()
            || self.state["cooler"]["connected"] == true
        {
            return;
        }
        self.start(Service::Cooler, false);
        if self
            .app
            .state::<Hardware>()
            .cooler
            .lock()
            .unwrap()
            .is_some()
        {
            self.send(
                Service::Cooler,
                json!({"action": if scan { "scan" } else { "list" }}),
            );
        }
    }

    fn connect_lighting(&mut self) {
        if self.lighting_supported && self.state["lighting"]["stage"] == "idle" && !self.closing {
            self.patch(
                "lighting",
                json!({"stage": "starting", "feedback": "正在连接 ITE 灯控"}),
            );
            self.start(Service::Lighting, false);
        }
    }

    fn turbo_policy(&mut self, enabled: bool) {
        if self.state["turbo"]["busy"] == true {
            return;
        }
        let ready = self.state["turbo"]["stage"] == "ready";
        if !ready && self.state["turbo"]["stage"] != "idle" {
            return;
        }
        if !ready && !enabled {
            self.state["turbo"]["preferred"] = json!(false);
            if let Some(preferences) = &mut self.preferences {
                preferences.turbo = false;
            }
            self.persist();
            self.patch("turbo", json!({"feedback": "自动限制已关闭"}));
        } else if ready {
            self.patch(
                "turbo",
                json!({"busy": true, "feedback": "正在更新睿频限制"}),
            );
            self.send(
                Service::Turbo,
                json!({"action": "turbo_policy", "enabled": enabled}),
            );
        } else {
            self.patch(
                "turbo",
                json!({"stage": "starting", "busy": true, "feedback": "正在检查睿频控制权限"}),
            );
            self.start(Service::Turbo, false);
        }
    }

    fn action(&mut self, intent: Intent) {
        if self.closing {
            return;
        }
        match intent {
            Intent::SetTurboPolicy { enabled } => self.turbo_policy(enabled),
            Intent::ConnectLighting => self.connect_lighting(),
            Intent::ReadLighting
                if self.state["lighting"]["stage"] == "ready" && self.light.idle() =>
            {
                self.send(Service::Lighting, json!({"action": "status"}))
            }
            Intent::SetKeyboard { changes } if self.state["lighting"]["stage"] == "ready" => {
                merge(&mut self.state["lighting"]["keyboard"], changes.clone());
                self.patch("lighting", json!({"feedback": "等待发送设置"}));
                let keyboard = &self.state["lighting"]["keyboard"];
                if !changes["brightness"].is_null() {
                    self.light.schedule(
                        "brightness",
                        json!({"action": "brightness", "level": keyboard["brightness"]}),
                    );
                } else {
                    self.light.schedule("effect", json!({"action": "effect", "name": keyboard["name"], "speed": keyboard["speed"], "direction": keyboard["direction"], "color": keyboard["color"]}));
                }
            }
            Intent::SetChassis { zone, changes }
                if self.state["lighting"]["stage"] == "ready"
                    && self.state["lighting"]["probe"]["zones"]
                        .as_array()
                        .is_some_and(|zones| zones.contains(&json!(zone))) =>
            {
                let settings = &mut self.state["lighting"]["chassis"][&zone];
                merge(settings, changes.clone());
                if changes["name"].is_string()
                    && changes["name"] != "off"
                    && settings["brightness"] == 0
                {
                    settings["brightness"] = json!(60);
                }
                let mut request = settings.clone();
                merge(&mut request, json!({"action": "chassis", "zone": zone}));
                self.state["lighting"]["zoneFeedback"][&zone] = json!("等待发送");
                self.light.schedule(&zone, request);
            }
            Intent::SelectCooler { path } => self.state["cooler"]["selected"] = json!(path),
            Intent::FindCooler { scan } => self.find_cooler(scan),
            Intent::ToggleCooler if self.state["cooler"]["pending"].is_null() => {
                if self.state["cooler"]["connected"] == true {
                    self.retry = None;
                    self.state["cooler"]["automatic"] = json!(false);
                    self.cooler.staged.clear();
                    self.cooler.due = None;
                    self.send(Service::Cooler, json!({"action": "disconnect"}));
                } else {
                    self.state["cooler"]["automatic"] = json!(true);
                    let selected = self.state["cooler"]["selected"].as_str().unwrap();
                    if selected.is_empty() {
                        self.find_cooler(false);
                    } else {
                        self.send(
                            Service::Cooler,
                            json!({"action": "connect", "path": selected}),
                        );
                    }
                }
            }
            Intent::SetPump { mode, duty }
                if self.state["cooler"]["connected"] == true
                    && !self.state["cooler"]["meter"].is_null() =>
            {
                self.patch("cooler", json!({"pump": mode, "pumpDuty": duty}));
                self.cooler.schedule(
                    "pump",
                    json!({"action": "pump", "mode": mode, "duty": duty}),
                );
            }
            Intent::SetFan { duty }
                if self.state["cooler"]["connected"] == true
                    && matches!(self.state["cooler"]["meter"].as_u64(), Some(1 | 2)) =>
            {
                self.state["cooler"]["fanDuty"] = json!(duty);
                self.cooler
                    .schedule("fan", json!({"action": "fan", "duty": duty}));
            }
            Intent::SetCoolerLight { zone, changes }
                if self.state["cooler"]["connected"] == true
                    && (zone == "tank"
                        || self.state["cooler"]["connectedName"]
                            .as_str()
                            .unwrap()
                            .to_uppercase()
                            .contains("LCT22002")) =>
            {
                let settings = &mut self.state["cooler"]["lights"][&zone];
                merge(settings, changes);
                let mut request = settings.clone();
                merge(&mut request, json!({"action": "lighting", "zone": zone}));
                self.cooler.schedule(&zone, request);
            }
            _ => {}
        }
    }

    fn discover(&mut self) {
        // 偏好只在首次页面迁移后已知。纯托盘首次启动不能猜测用户的睿频选择。
        if self.preferences.is_none() || self.closing {
            return;
        }
        let result = session_telemetry();
        if !self.turbo_attempted && result["cpu_turbo_restricted"].is_boolean() {
            self.turbo_attempted = true;
            if self.state["turbo"]["preferred"] == true {
                self.turbo_policy(true);
            }
        }
        self.lighting_supported = result["model"]["sys_vendor"] == "MECHREVO"
            && result["model"]["board_name"] == "YAOSHI Series-X6AR55xY"
            && result["lighting_usb"]
                .as_array()
                .is_some_and(|devices| devices.iter().any(|device| device["id"] == "048d:600b"));
        if self.lighting_supported && !self.lighting_attempted {
            self.lighting_attempted = true;
            self.connect_lighting();
        } else if !self.lighting_supported {
            self.patch(
                "lighting",
                json!({"feedback": "当前未识别到受支持的 ITE 键盘灯控"}),
            );
        }
    }

    fn reset_cooler(&mut self) {
        self.cooler = Queue::default();
        self.patch("cooler", json!({"connected": false, "connectedName": "", "firmware": "", "meter": null, "pending": null, "coolingSent": "", "lightsSent": ""}));
    }

    fn receive(&mut self, event: WorkerEvent) {
        let WorkerEvent {
            service,
            kind,
            data,
        } = event;
        if kind == "exit" {
            match service {
                Service::Cooler => {
                    self.reset_cooler();
                    self.patch("cooler", json!({"devices": {}, "selected": ""}));
                    self.retry(
                        data["detail"]
                            .as_str()
                            .filter(|v| !v.is_empty())
                            .unwrap_or("水冷箱助手已退出")
                            .into(),
                        30,
                    );
                }
                _ => {
                    let name = if service == Service::Lighting {
                        "lighting"
                    } else {
                        "turbo"
                    };
                    if data["code"] == 77
                        && self.state[name]["stage"] == "starting"
                        && !self.closing
                    {
                        self.patch(name, json!({"stage": "authorizing", "feedback": "请在系统窗口中授权本次运行的灯控和睿频控制"}));
                        self.start(service, true);
                    } else {
                        let feedback = if data["code"] == 126 {
                            if service == Service::Lighting {
                                "已取消灯控授权"
                            } else {
                                "已取消睿频授权"
                            }
                        } else {
                            data["detail"].as_str().filter(|v| !v.is_empty()).unwrap_or(
                                if service == Service::Lighting {
                                    "灯控连接已断开"
                                } else {
                                    "睿频控制会话已结束"
                                },
                            )
                        };
                        self.patch(name, json!({"stage": "idle", "busy": false, "actual": null, "feedback": feedback}));
                        if service == Service::Lighting {
                            self.light = Queue::default();
                            self.state["lighting"]["probe"] =
                                json!({"zones": [], "status": "disconnected"});
                        }
                    }
                }
            }
        } else {
            match service {
                Service::Lighting => self.light_reply(data),
                Service::Cooler => self.cooler_reply(data),
                Service::Turbo => {
                    if data["turbo"].is_object() {
                        let turbo = &data["turbo"];
                        let enabled = turbo["enabled"] == true;
                        let feedback = if !enabled {
                            "自动限制已关闭"
                        } else if turbo["power_source"] == "external" {
                            "外接电源，使用系统睿频设置"
                        } else if turbo["power_source"] == "battery" {
                            if turbo["restricted"] == true {
                                "电池供电，睿频已限制"
                            } else {
                                "电池供电，当前由系统控制睿频"
                            }
                        } else {
                            "供电来源未知，使用系统睿频设置"
                        };
                        let changed = self.state["turbo"]["preferred"] != enabled;
                        self.patch("turbo", json!({"stage": "ready", "busy": false, "actual": turbo, "preferred": enabled, "feedback": feedback}));
                        if changed {
                            if let Some(preferences) = &mut self.preferences {
                                preferences.turbo = enabled;
                            }
                            self.persist();
                        }
                    } else if data["error"].is_string() {
                        self.patch("turbo", json!({"busy": false, "feedback": data["error"]}));
                    }
                }
            }
        }
    }

    fn sync_light(&mut self, actual: &Value) {
        let known = if actual["powered"] == true {
            self.state["catalog"]["keyboard"]
                .as_array()
                .unwrap()
                .iter()
                .find(|mode| mode["code"] == actual["mode"])
                .map(|mode| mode["id"].as_str().unwrap())
                .unwrap_or("")
        } else {
            "off"
        };
        let mut patch = json!({"brightness": actual["brightness"], "name": known});
        if actual["speed"]
            .as_u64()
            .is_some_and(|v| (1..=10).contains(&v))
        {
            patch["speed"] = actual["speed"].clone();
        }
        if known == "wave"
            && actual["direction"]
                .as_u64()
                .is_some_and(|v| (1..=4).contains(&v))
        {
            patch["direction"] = actual["direction"].clone();
        }
        merge(&mut self.state["lighting"]["keyboard"], patch);
    }

    fn light_reply(&mut self, reply: Value) {
        let request = self.light.active.take().unwrap_or(Value::Null);
        let initial = self.state["lighting"]["stage"] != "ready";
        if request["action"] == "chassis" {
            let zone = request["zone"].as_str().unwrap();
            let actual = &reply["chassis"];
            if actual.is_object() && reply["error"].is_null() {
                let mut settings = effect(actual["brightness"].as_u64().unwrap() as u8);
                merge(
                    &mut settings,
                    json!({"name": actual["name"], "speed": request["speed"], "color": request["color"]}),
                );
                if let Some(preferences) = &mut self.preferences {
                    preferences.chassis[zone] = settings;
                }
                self.persist();
            }
            let pending = self.light.contains(zone);
            if !pending {
                self.state["lighting"]["chassis"][zone] = self
                    .preferences
                    .as_ref()
                    .and_then(|p| p.chassis.get(zone))
                    .cloned()
                    .unwrap_or_else(|| effect(60));
            }
            let feedback = if pending {
                json!("等待发送")
            } else if reply["error"].is_string() {
                reply["error"].clone()
            } else if actual.is_object() {
                json!({"key": "最近发送 · {mode} · {brightness}%", "values": {"mode": self.label("chassis", &actual["name"]), "brightness": actual["brightness"]}})
            } else {
                json!("机身灯控未回复")
            };
            self.state["lighting"]["zoneFeedback"][zone] = feedback;
            self.state["lighting"]["busy"] = json!(false);
        } else if reply["state"].is_object() {
            let probe = reply
                .get("chassis_probe")
                .unwrap_or(&self.state["lighting"]["probe"])
                .clone();
            self.patch(
                "lighting",
                json!({"stage": "ready", "actual": reply["state"], "busy": false, "probe": probe,
                "feedback": if initial { "已连接，改动自动发送" } else { "设备已读回设置" }}),
            );
            if initial
                || (matches!(request["action"].as_str(), Some("status" | "brightness"))
                    && self.light.idle())
            {
                self.sync_light(&reply["state"]);
            }
            if request["action"] == "effect" && !self.light.contains("brightness") {
                self.state["lighting"]["keyboard"]["brightness"] =
                    reply["state"]["brightness"].clone();
            }
        } else {
            self.patch("lighting", json!({"busy": false, "feedback": reply.get("error").unwrap_or(&json!("灯控助手未返回状态"))}));
        }
    }

    fn label(&self, group: &str, id: &Value) -> Value {
        self.state["catalog"][group]
            .as_array()
            .unwrap()
            .iter()
            .find(|item| item["id"] == *id)
            .map(|item| json!({"key": item["label"]}))
            .unwrap_or_else(|| id.clone())
    }

    fn cooler_reply(&mut self, reply: Value) {
        if reply["event"] == "water_flow" {
            self.state["cooler"]["meter"] = reply["meter"].clone();
            return;
        }
        if reply["event"] == "firmware" {
            self.state["cooler"]["firmware"] = reply["version"].clone();
            return;
        }
        let request = self.cooler.active.take().unwrap_or(Value::Null);
        self.state["cooler"]["pending"] = Value::Null;
        match reply["event"].as_str() {
            Some("devices") => {
                let devices = reply["devices"].as_object().unwrap();
                let old = self.state["cooler"]["selected"].as_str().unwrap();
                let selected = if devices.contains_key(old) {
                    old
                } else {
                    devices.keys().next().map(String::as_str).unwrap_or("")
                };
                self.patch("cooler", json!({"devices": devices, "selected": selected,
                    "feedback": if selected.is_empty() { json!("附近未发现水冷箱") } else { json!({"key": "已发现 {count} 台水冷箱", "values": {"count": devices.len()}}) }}));
                if self.state["cooler"]["automatic"] == true && !self.closing {
                    let scanned = request["action"] == "scan";
                    let candidates: Vec<_> = devices
                        .iter()
                        .filter(|(_, item)| {
                            item["known_model"] == true
                                && (item["connected"] == true
                                    || (scanned && item["nearby"] == true))
                        })
                        .map(|(path, _)| path.clone())
                        .collect();
                    let selected = if !self.preferred_cooler.is_empty() {
                        self.preferred_cooler.clone()
                    } else if candidates.len() == 1 {
                        candidates[0].clone()
                    } else {
                        String::new()
                    };
                    if candidates.contains(&selected) {
                        self.state["cooler"]["selected"] = json!(selected);
                        self.send(
                            Service::Cooler,
                            json!({"action": "connect", "path": selected}),
                        );
                    } else if !scanned {
                        self.find_cooler(true);
                    } else if self.preferred_cooler.is_empty() && candidates.len() > 1 {
                        self.patch("cooler", json!({"feedback": "发现多台水冷箱，请选择设备"}));
                    } else {
                        self.retry(
                            if self.preferred_cooler.is_empty() {
                                "附近未发现水冷箱"
                            } else {
                                "等待上次连接的水冷箱"
                            }
                            .into(),
                            30,
                        );
                    }
                }
            }
            Some("connected") => {
                self.preferred_cooler = reply
                    .get("path")
                    .unwrap_or(&self.state["cooler"]["selected"])
                    .as_str()
                    .unwrap()
                    .into();
                self.patch("cooler", json!({"connected": true, "connectedName": reply["name"], "selected": self.preferred_cooler,
                    "feedback": {"key": "正在监测 {device}", "values": {"device": reply["name"]}}}));
            }
            Some("disconnected") => {
                self.reset_cooler();
                self.retry(
                    reply["reason"].as_str().unwrap_or("蓝牙连接已断开").into(),
                    1,
                );
            }
            Some("sent") => {
                match reply["component"].as_str() {
                    Some("pump") => {
                        self.state["cooler"]["coolingSent"] = json!({"key": "已发送水泵 {mode} · {duty}%", "values": {"mode": self.label("pump", &reply["value"]), "duty": reply["duty"]}})
                    }
                    Some("fan") => {
                        self.state["cooler"]["coolingSent"] = json!({"key": "已发送箱体风扇 {duty}%", "values": {"duty": reply["value"]}})
                    }
                    Some("lighting") => {
                        self.state["cooler"]["lightsSent"] = json!({"key": "已发送{zone} · {mode}", "values": {"zone": {"key": if reply["zone"] == "tank" { "水箱灯" } else { "冷排灯" }}, "mode": self.label("cooler_lights", &reply["value"])}})
                    }
                    _ => {}
                }
                self.patch("cooler", json!({"feedback": "设备已接收请求"}));
            }
            _ => {
                let error = reply["message"]
                    .as_str()
                    .or(reply["error"].as_str())
                    .unwrap_or("水冷箱操作失败");
                if matches!(
                    request["action"].as_str(),
                    Some("list" | "scan" | "connect")
                ) {
                    self.retry(error.into(), 30);
                } else {
                    self.patch("cooler", json!({"feedback": error}));
                }
            }
        }
    }

    fn tick(&mut self) {
        let now = Instant::now();
        if !self.closing {
            if self.retry.is_some_and(|due| due <= now) {
                self.retry = None;
                self.find_cooler(false);
            }
            if self.preferences.is_some()
                && self.discover <= now
                && (!self.lighting_attempted || !self.turbo_attempted)
            {
                self.discover = now + Duration::from_secs(30);
                self.discover();
                self.publish();
            }
        }
        if let Some(request) = self.light.next(now) {
            self.send(Service::Lighting, request);
            self.publish();
        }
        if self.state["cooler"]["connected"] == true {
            if let Some(request) = self.cooler.next(now) {
                self.send(Service::Cooler, request);
                self.publish();
            }
        }
    }

    fn wait_duration(&self, shutdown: Option<Instant>, stopped: Option<Instant>) -> Duration {
        // 无待办时阻塞在通道上，避免托盘驻留用固定心跳唤醒硬件线程。
        let discovery = (!self.closing
            && self.preferences.is_some()
            && (!self.lighting_attempted || !self.turbo_attempted))
            .then_some(self.discover);
        let light = (self.light.active.is_none() && !self.light.staged.is_empty())
            .then(|| self.light.due.unwrap_or_else(Instant::now));
        let cooler = (self.state["cooler"]["connected"] == true
            && self.cooler.active.is_none()
            && !self.cooler.staged.is_empty())
        .then(|| self.cooler.due.unwrap_or_else(Instant::now));
        [discovery, self.retry, light, cooler, shutdown, stopped]
            .into_iter()
            .flatten()
            .min()
            .map_or(Duration::from_secs(60), |due| {
                due.saturating_duration_since(Instant::now())
            })
    }
}

pub fn worker_event(app: &AppHandle, event: WorkerEvent) {
    let _ = app.state::<Session>().tx.send(Message::Worker(event));
}

#[tauri::command]
pub fn session_snapshot(session: State<'_, Session>) -> Snapshot {
    session.snapshot.lock().unwrap().clone()
}

#[tauri::command]
pub async fn session_attach(
    session: State<'_, Session>,
    preferences: Option<Preferences>,
) -> Result<Snapshot, String> {
    if let Some(preferences) = &preferences {
        validate_preferences(preferences)?;
    }
    let (tx, rx) = mpsc::channel();
    session
        .tx
        .send(Message::Attach(preferences, tx))
        .map_err(|e| e.to_string())?;
    tauri::async_runtime::spawn_blocking(move || rx.recv().map_err(|e| e.to_string())?)
        .await
        .map_err(|e| e.to_string())?
}

#[tauri::command]
pub fn session_action(session: State<'_, Session>, intent: Intent) -> Result<(), String> {
    intent.validate()?;
    session
        .tx
        .send(Message::Action(intent))
        .map_err(|e| e.to_string())
}

pub fn shutdown(app: &AppHandle) {
    let _ = app.state::<Session>().tx.send(Message::Shutdown);
}

pub fn wake(app: &AppHandle) {
    let _ = app.state::<Session>().tx.send(Message::Wake);
}

pub fn install(app: &App) -> Result<(), Box<dyn std::error::Error>> {
    let path = app
        .path()
        .app_config_dir()?
        .join("hardware-preferences-v1.json");
    let preferences = match fs::read(&path) {
        Ok(bytes) => match serde_json::from_slice::<Preferences>(&bytes)
            .map_err(|e| e.to_string())
            .and_then(|p| validate_preferences(&p).map(|()| p))
        {
            Ok(preferences) => Some(preferences),
            Err(error) => {
                eprintln!("无法读取硬件偏好，等待界面迁移：{error}");
                None
            }
        },
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => {
            eprintln!("无法读取硬件偏好，等待界面迁移：{error}");
            None
        }
    };
    let (tx, rx) = mpsc::channel();
    let state = initial_state();
    app.manage(Session {
        tx,
        snapshot: Mutex::new(Snapshot {
            revision: 0,
            state: state.clone(),
        }),
    });
    let app = app.handle().clone();
    thread::spawn(move || {
        let mut controller = Controller {
            app,
            state,
            revision: 0,
            preferences,
            path,
            light: Queue::default(),
            cooler: Queue::default(),
            preferred_cooler: String::new(),
            retry: None,
            discover: Instant::now(),
            lighting_supported: false,
            lighting_attempted: false,
            turbo_attempted: false,
            closing: false,
        };
        controller.load_preferences();
        controller.find_cooler(false);
        controller.publish();
        let mut shutdown_deadline = None;
        let mut stop_deadline = None;
        loop {
            let system_idle = controller
                .app
                .state::<Hardware>()
                .system_pending
                .load(std::sync::atomic::Ordering::Acquire)
                == 0;
            let shutdown_wakeup =
                shutdown_deadline.filter(|due| system_idle || *due > Instant::now());
            match rx.recv_timeout(controller.wait_duration(shutdown_wakeup, stop_deadline)) {
                Ok(Message::Wake) => {}
                Ok(Message::Action(intent)) => {
                    controller.action(intent);
                    controller.publish();
                }
                Ok(Message::Worker(event)) => {
                    controller.receive(event);
                    controller.publish();
                }
                Ok(Message::Attach(preferences, reply)) => {
                    let result = migrate_preferences(
                        &controller.path,
                        &mut controller.preferences,
                        preferences,
                    )
                    .map(|migrated| {
                        if migrated {
                            controller.load_preferences();
                            controller.discover = Instant::now();
                        }
                    });
                    let snapshot = controller.publish();
                    let _ = reply.send(result.map(|()| snapshot));
                }
                Ok(Message::Shutdown) => {
                    controller.closing = true;
                    controller.retry = None;
                    controller.light.due = None;
                    controller.cooler.due = None;
                    shutdown_deadline = Some(Instant::now() + Duration::from_secs(12));
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
                Err(mpsc::RecvTimeoutError::Timeout) => {}
            }
            controller.tick();
            if controller
                .app
                .state::<Hardware>()
                .system_pending
                .load(std::sync::atomic::Ordering::Acquire)
                == 0
                && shutdown_deadline.is_some_and(|due| {
                    (controller.light.idle() && controller.cooler.idle()) || due <= Instant::now()
                })
            {
                // 所有系统操作也由 Rust 排空；销毁窗口不会释放助手 stdin。
                let hardware = controller.app.state::<Hardware>();
                let _guard = hardware.system.lock().unwrap();
                hardware.stop_all();
                shutdown_deadline = None;
                stop_deadline = Some(Instant::now() + Duration::from_secs(3));
            }
            if stop_deadline.is_some_and(|due| {
                let hardware = controller.app.state::<Hardware>();
                due <= Instant::now()
                    || [Service::Lighting, Service::Cooler, Service::Turbo]
                        .iter()
                        .all(|&service| hardware.worker(service).lock().unwrap().is_none())
                        && hardware.authorized.lock().unwrap().is_none()
            }) {
                controller.app.exit(0);
                break;
            }
        }
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn queue_coalesces_settings_without_overlapping_receipts() {
        let mut queue = Queue::default();
        let now = Instant::now();
        queue.schedule("pump", json!({"action": "pump", "duty": 20}));
        queue.schedule("fan", json!({"action": "fan", "duty": 40}));
        queue.schedule("pump", json!({"action": "pump", "duty": 60}));
        assert!(queue.next(now).is_none());
        let first = queue.next(now + Duration::from_secs(1)).unwrap();
        assert_eq!(first["duty"], 60);
        queue.active = Some(first);
        assert!(queue.next(now + Duration::from_secs(1)).is_none());
        assert!(!queue.idle());
        queue.active.take();
        assert_eq!(
            queue.next(now + Duration::from_secs(1)).unwrap()["action"],
            "fan"
        );
        assert!(queue.idle());
    }

    #[test]
    fn legacy_preferences_are_migrated_once_and_unknown_is_not_false() {
        let directory =
            std::env::temp_dir().join(format!("revo-preferences-test-{}", std::process::id()));
        let path = directory.join("hardware-preferences-v1.json");
        let mut current = None;
        assert!(migrate_preferences(&path, &mut current, None).is_err());
        assert!(current.is_none());
        assert!(!path.exists());
        let preferences = Preferences {
            turbo: true,
            chassis: json!({"front": effect(42)}),
        };
        assert!(migrate_preferences(&path, &mut current, Some(preferences)).unwrap());
        assert!(!migrate_preferences(
            &path,
            &mut current,
            Some(Preferences {
                turbo: false,
                chassis: json!({})
            })
        )
        .unwrap());
        let stored: Preferences = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert!(stored.turbo);
        assert_eq!(stored.chassis["front"]["brightness"], 42);
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn malformed_user_changes_are_rejected_before_entering_the_session() {
        for value in [
            json!({"action": "set_keyboard", "changes": null}),
            json!({"action": "set_keyboard", "changes": {"brightness": 101}}),
            json!({"action": "set_cooler_light", "zone": "unknown", "changes": {"mode": "static"}}),
        ] {
            assert!(serde_json::from_value::<Intent>(value)
                .unwrap()
                .validate()
                .is_err());
        }
    }
}
