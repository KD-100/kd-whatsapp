//! Speaks MCP with KDCode over stdin and stdout.
use crate::tools::App;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::io::{BufRead, Write};
use std::sync::Arc;
use tokio::sync::mpsc;
use tokio::task::AbortHandle;

pub async fn serve(app: Arc<App>) {
    let (say, mut said) = mpsc::unbounded_channel::<Value>();
    let writer = std::thread::spawn(move || {
        while let Some(message) = said.blocking_recv() {
            let mut out = std::io::stdout().lock();
            if writeln!(out, "{message}").and_then(|()| out.flush()).is_err() {
                return;
            }
        }
    });
    let (hear, mut heard) = mpsc::unbounded_channel::<Value>();
    std::thread::spawn(move || {
        for line in std::io::stdin().lock().lines() {
            let Ok(line) = line else { return };
            match serde_json::from_str(&line) {
                Ok(message) => {
                    if hear.send(message).is_err() {
                        return;
                    }
                }
                Err(e) => eprintln!("not a message: {e}"),
            }
        }
    });

    // So that a call the agent gives up on stops, too.
    let mut running: HashMap<String, AbortHandle> = HashMap::new();
    while let Some(message) = heard.recv().await {
        running.retain(|_, task| !task.is_finished());
        let method = message["method"].as_str().unwrap_or_default().to_string();
        let params = message["params"].clone();
        if method == "notifications/cancelled"
            && let Some(task) = running.remove(&params["requestId"].to_string())
        {
            task.abort();
        }
        let id = message["id"].clone();
        if id.is_null() || method.is_empty() {
            continue;
        }
        let (app, say, key) = (app.clone(), say.clone(), id.to_string());
        let task = tokio::spawn(async move {
            let answer = match method.as_str() {
                "initialize" => json!({ "result": {
                    "protocolVersion": params["protocolVersion"].as_str().unwrap_or("2025-06-18"),
                    "capabilities": { "tools": {} },
                    "serverInfo": { "name": "whatsapp", "version": env!("CARGO_PKG_VERSION") },
                } }),
                "ping" => json!({ "result": {} }),
                "tools/list" => json!({ "result": { "tools": crate::tools::list() } }),
                "tools/call" => json!({ "result": app.call(&params).await }),
                _ => json!({ "error": { "code": -32601, "message": "not supported" } }),
            };
            let mut answer = answer;
            answer["jsonrpc"] = "2.0".into();
            answer["id"] = id;
            let _ = say.send(answer);
        });
        running.insert(key, task.abort_handle());
    }
    // KDCode is gone.
    for task in running.into_values() {
        task.abort();
    }
    app.stop().await;
    drop(say);
    drop(app);
    let _ = tokio::time::timeout(std::time::Duration::from_secs(1), tokio::task::spawn_blocking(move || writer.join())).await;
}
