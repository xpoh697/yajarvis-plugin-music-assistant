//! YaJarvis `api: 2` stdio JSON-RPC wrapper for Music Assistant + Sendspin playback.

use jarvis_music_assistant::MusicAssistantPlugin;
use jarvis_music_assistant::sendspin::HostSink;
use jarvis_plugin_sdk::process::{self, HostLink};
use jarvis_plugin_sdk::{Map, Plugin, Response, Value, json};
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

struct HostLinkSink(HostLink);

impl HostSink for HostLinkSink {
    fn call(
        &self,
        method: &'static str,
        params: Value,
        timeout: Duration,
    ) -> Pin<Box<dyn Future<Output = Result<Value, String>> + Send>> {
        let link = self.0.clone();
        Box::pin(async move { link.call(method, params, timeout).await })
    }
}

struct Wrapper(MusicAssistantPlugin);

impl Plugin for Wrapper {
    fn tools(&self) -> Vec<Value> {
        self.0.tools()
    }

    fn configure(&self, settings: Map<String, Value>) {
        self.0.configure(&settings);
    }

    fn stop(&self) {
        self.0.stop();
    }

    fn request(&self, method: &str, params: Value) -> Response<'_> {
        let method = method.to_owned();
        Box::pin(async move {
            match method.as_str() {
                "event" => {
                    self.0.on_event(&params);
                    Ok(Value::Null)
                }
                "command" => {
                    let text = params.as_str().unwrap_or("");
                    match self.0.handle_command(text).await {
                        Some(answer) => Ok(json!(answer)),
                        None => Ok(Value::Null),
                    }
                }
                "tool" => {
                    let name = params["name"].as_str().unwrap_or("");
                    let args = &params["arguments"];
                    self.0.call_tool(name, args).await.map(|s| json!(s))
                }
                "panel.action" => self.0.handle_panel_action(&params).await,
                "music" => self.0.handle_music_rpc(&params).await,
                "volume" => {
                    self.0.handle_volume(&params);
                    Ok(Value::Null)
                }
                _ => Ok(Value::Null),
            }
        })
    }
}

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let worker_slot: Arc<std::sync::Mutex<Option<Arc<jarvis_music_assistant::sendspin::SendspinWorker>>>> =
        Arc::new(std::sync::Mutex::new(None));
    let slot_init = worker_slot.clone();
    let res = process::serve_rpc(move |init, host| {
        let sink: Arc<dyn HostSink> = Arc::new(HostLinkSink(host));
        let plugin = MusicAssistantPlugin::new_with_data_dir_and_host(
            &init.settings,
            std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from(".")),
            sink,
        );
        if let Ok(mut guard) = slot_init.lock() {
            *guard = Some(plugin.sendspin_worker());
        }
        Ok(Box::new(Wrapper(plugin)))
    })
    .await;
    if let Err(err) = res {
        eprintln!("music-assistant plugin error: {err}");
    }
    let worker = worker_slot.lock().ok().and_then(|mut g| g.take());
    if let Some(w) = worker {
        w.stop_graceful().await;
    }
}
