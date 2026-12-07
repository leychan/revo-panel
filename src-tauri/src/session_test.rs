//! Opt-in simulation for lifecycle checks. Never built into ordinary packages.
//! The same executable supplies fake helpers; no hardware or polkit is accessed.
use crate::{desktop, linux, session, Service, WorkerEvent};
use serde_json::{json, Value};
use std::{
    fs::OpenOptions,
    io::{BufRead, BufReader, Write},
    os::unix::net::UnixListener,
    process::ExitCode,
    sync::atomic::{AtomicU64, Ordering},
    thread,
    time::Duration,
};
use tauri::{App, Manager};

fn journal(value: Value) {
    let path = std::env::var_os("REVO_PANEL_TEST_JOURNAL").expect("simulation journal");
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .unwrap();
    let mut line = serde_json::to_vec(&json!({"pid": std::process::id(), "event": value})).unwrap();
    line.push(b'\n');
    file.write_all(&line).unwrap();
}

pub fn telemetry() -> Value {
    static COUNT: AtomicU64 = AtomicU64::new(0);
    let count = COUNT.fetch_add(1, Ordering::Relaxed) + 1;
    journal(json!({"telemetry": count}));
    json!({"kernel": "simulation", "model": {"sys_vendor": "MECHREVO", "product_name": "simulation", "board_name": "YAOSHI Series-X6AR55xY", "bios_version": "simulation"},
        "cpu_times": [count * 100, count * 70], "temperatures": [], "fans": [], "batteries": [],
        "power_sources": [], "usb_c_ports": [], "cpu_turbo_restricted": false,
        "nvidia_runtime": "not_detected", "lighting_usb": [{"id": "048d:600b"}]})
}

pub fn helper(mode: &std::ffi::OsStr) -> ExitCode {
    journal(json!({"start": mode.to_string_lossy()}));
    if matches!(
        mode.to_str(),
        Some("--lighting-session" | "--turbo-session")
    ) {
        return ExitCode::from(77);
    }
    let controls = mode == "--controls-session";
    if !controls && mode != "--cooler-session" {
        return ExitCode::FAILURE;
    }
    if controls {
        linux::emit(&json!({"ready": true})).unwrap();
    }
    for line in std::io::stdin().lock().lines() {
        let request: Value = serde_json::from_str(&line.unwrap()).unwrap();
        journal(json!({"request": request}));
        let service = if controls {
            request["service"].as_str().unwrap()
        } else {
            "cooler"
        };
        let input = if controls {
            &request["request"]
        } else {
            &request
        };
        let reply = match service {
            "lighting" if input["action"] == "chassis" => {
                json!({"chassis": {"name": input["name"], "brightness": input["brightness"]}})
            }
            "lighting" => {
                json!({"state": {"powered": true, "mode": 1, "brightness": 25, "speed": 5, "direction": 1}, "chassis_probe": {"zones": ["front"], "status": "ready"}})
            }
            "turbo" => {
                json!({"turbo": {"enabled": input["enabled"], "restricted": input["enabled"], "power_source": "battery"}})
            }
            "cooler" => match input["action"].as_str().unwrap() {
                "list" | "scan" => {
                    json!({"event": "devices", "devices": {"/mock/cooler": {"name": "LCT22002", "known_model": true, "connected": true, "nearby": true}}})
                }
                "connect" => {
                    json!({"event": "connected", "path": input["path"], "name": "LCT22002"})
                }
                "disconnect" => json!({"event": "disconnected", "reason": "simulation"}),
                "pump" | "fan" | "lighting" => {
                    // 77 is a fixture value for a receipt arriving after the 30s WebView release.
                    thread::sleep(if input["action"] == "pump" && input["duty"] == 77 {
                        Duration::from_secs(32)
                    } else {
                        Duration::from_millis(300)
                    });
                    json!({"event": "sent", "component": input["action"], "value": if input["action"] == "pump" { input["mode"].clone() } else { input["duty"].clone() }, "duty": input["duty"], "zone": input["zone"]})
                }
                _ => json!({"event": "error", "message": "unknown simulation command"}),
            },
            _ => unreachable!(),
        };
        let output = if controls {
            json!({"service": service, "kind": "message", "data": reply})
        } else {
            reply
        };
        linux::emit(&output).unwrap();
        if service == "cooler" && input["action"] == "connect" {
            linux::emit(&json!({"event": "water_flow", "meter": 1})).unwrap();
            linux::emit(&json!({"event": "firmware", "version": "simulation"})).unwrap();
        }
    }
    journal(json!({"eof": mode.to_string_lossy()}));
    ExitCode::SUCCESS
}

pub fn install(app: &App) {
    let socket = std::env::var_os("REVO_PANEL_TEST_SOCKET").expect("simulation socket");
    let listener = UnixListener::bind(socket).unwrap();
    let app = app.handle().clone();
    thread::spawn(move || {
        for stream in listener.incoming() {
            let mut stream = stream.unwrap();
            let mut line = String::new();
            BufReader::new(&stream).read_line(&mut line).unwrap();
            let command: Value = serde_json::from_str(&line).unwrap();
            let handle = app.clone();
            let (tx, rx) = std::sync::mpsc::channel();
            app.run_on_main_thread(move || {
                match command["action"].as_str().unwrap() {
                    "show" => desktop::show_window(&handle),
                    "hide" => desktop::hide_window(&handle),
                    "close" => { handle.get_webview_window("main").unwrap().close().unwrap(); }
                    "minimize" => { handle.get_webview_window("main").unwrap().minimize().unwrap(); }
                    "exit" => desktop::request_exit(&handle),
                    "intent" => { session::session_action(handle.state(), serde_json::from_value(command["intent"].clone()).unwrap()).unwrap(); }
                    "inject" => {
                        let service: Service = serde_json::from_value(command["service"].clone()).unwrap();
                        session::worker_event(&handle, WorkerEvent { service, kind: "message", data: command["data"].clone() });
                    }
                    "eval" => { handle.get_webview_window("main").unwrap().eval(command["script"].as_str().unwrap()).unwrap(); }
                    "status" => {}
                    _ => panic!("unknown simulation operation"),
                }
                let window = handle.get_webview_window("main");
                let snapshot = session::session_snapshot(handle.state());
                let display = desktop::display_active(handle.clone());
                tx.send(json!({"window": window.is_some(), "visible": window.as_ref().is_some_and(|w| w.is_visible().unwrap()), "minimized": window.as_ref().is_some_and(|w| w.is_minimized().unwrap()), "display": display, "snapshot": snapshot})).unwrap();
            }).unwrap();
            writeln!(stream, "{}", rx.recv().unwrap()).unwrap();
        }
    });
}
