//! Background resource monitor for the TUI status line — system CPU/RAM, GPU/VRAM
//! (best-effort via `nvidia-smi`), this process's own footprint, and a liveness
//! ping of the model endpoint (so you can see at a glance whether the model server
//! is up and which model it's serving). Polls on a timer into a
//! shared snapshot the render loop reads each frame.

use std::process::Command;
use std::sync::Arc;
use std::time::Duration;

use sysinfo::{Pid, ProcessesToUpdate, System};
use tokio::sync::Mutex;

/// Snapshot of system resource usage.
#[derive(Debug, Clone, Default)]
pub struct ResourceSnapshot {
    /// System-wide.
    pub cpu_percent: f32,
    pub ram_used_gb: f32,
    pub ram_total_gb: f32,
    pub gpu: Option<GpuSnapshot>,
    /// This process (huginn).
    pub proc_cpu_percent: f32,
    pub proc_ram_mb: f32,
    /// Model-endpoint connection status.
    pub llm_connected: bool,
    pub llm_model: Option<String>,
}

#[derive(Debug, Clone)]
pub struct GpuSnapshot {
    pub util_percent: u32,
    pub mem_used_mb: u32,
    pub mem_total_mb: u32,
}

/// Shared resource state, polled in the background.
pub type SharedResources = Arc<Mutex<ResourceSnapshot>>;

/// The `/v1/models` URL for a model `base_url`. Huginn's `base_url` already ends
/// in `/v1` (e.g. `http://host:30123/v1`), so we just append `/models`; tolerate a
/// base without the `/v1` suffix too.
pub fn models_url(base_url: &str) -> String {
    let trimmed = base_url.trim_end_matches('/');
    if trimmed.ends_with("/v1") {
        format!("{trimmed}/models")
    } else {
        format!("{trimmed}/v1/models")
    }
}

/// Spawn a background task that polls CPU/RAM/GPU/LLM every `interval`, writing into
/// the provided `shared` handle. `models_url` is the full endpoint to ping for
/// liveness (see [`models_url`]); `api_key` is sent as a bearer token if present.
pub fn spawn_monitor(
    shared: SharedResources,
    interval: Duration,
    models_url: Option<String>,
    api_key: Option<String>,
) {
    let handle = shared;
    let http_client = reqwest::Client::builder()
        .timeout(Duration::from_secs(3))
        .build()
        .unwrap_or_default();

    tokio::spawn(async move {
        let mut sys = System::new_all();
        let pid = Pid::from_u32(std::process::id());
        let num_cpus = sys.cpus().len().max(1) as f32;

        // Prime the CPU measurements (first reading is always zero).
        sys.refresh_cpu_usage();
        sys.refresh_processes(ProcessesToUpdate::Some(&[pid]), true);
        tokio::time::sleep(Duration::from_millis(500)).await;

        loop {
            sys.refresh_cpu_usage();
            sys.refresh_memory();
            sys.refresh_processes(ProcessesToUpdate::Some(&[pid]), true);

            let cpu = sys.global_cpu_usage();
            let ram_used = sys.used_memory() as f32 / 1_073_741_824.0;
            let ram_total = sys.total_memory() as f32 / 1_073_741_824.0;

            // sysinfo reports per-core CPU (e.g. 800% max on 8 cores); normalize.
            let (proc_cpu, proc_ram) = sys
                .process(pid)
                .map(|p| {
                    let cpu = p.cpu_usage() / num_cpus;
                    let ram = p.memory() as f32 / 1_048_576.0;
                    (cpu, ram)
                })
                .unwrap_or((0.0, 0.0));

            let gpu = poll_nvidia_gpu();

            let (llm_connected, llm_model) = if let Some(ref url) = models_url {
                poll_llm(&http_client, url, api_key.as_deref()).await
            } else {
                (false, None)
            };

            {
                let mut snap = handle.lock().await;
                snap.cpu_percent = cpu;
                snap.ram_used_gb = ram_used;
                snap.ram_total_gb = ram_total;
                snap.gpu = gpu;
                snap.proc_cpu_percent = proc_cpu;
                snap.proc_ram_mb = proc_ram;
                snap.llm_connected = llm_connected;
                snap.llm_model = llm_model;
            }

            tokio::time::sleep(interval.saturating_sub(Duration::from_millis(200))).await;
        }
    });
}

/// Query NVIDIA GPU via `nvidia-smi`. Returns None if unavailable.
fn poll_nvidia_gpu() -> Option<GpuSnapshot> {
    let output = Command::new("nvidia-smi")
        .args([
            "--query-gpu=utilization.gpu,memory.used,memory.total",
            "--format=csv,noheader,nounits",
        ])
        .output()
        .ok()?;

    if !output.status.success() {
        return None;
    }

    let text = String::from_utf8_lossy(&output.stdout);
    let line = text.lines().next()?;
    let parts: Vec<&str> = line.split(',').map(|s| s.trim()).collect();
    if parts.len() < 3 {
        return None;
    }

    Some(GpuSnapshot {
        util_percent: parts[0].parse().ok()?,
        mem_used_mb: parts[1].parse().ok()?,
        mem_total_mb: parts[2].parse().ok()?,
    })
}

/// Ping the model endpoint's `/models`. Returns (connected, model_name).
async fn poll_llm(
    client: &reqwest::Client,
    url: &str,
    api_key: Option<&str>,
) -> (bool, Option<String>) {
    let mut req = client.get(url);
    if let Some(key) = api_key {
        req = req.bearer_auth(key);
    }
    let resp: reqwest::Response = match req.send().await {
        Ok(r) => r,
        Err(_) => return (false, None),
    };
    if !resp.status().is_success() {
        return (true, None);
    }
    let body: String = resp.text().await.unwrap_or_default();
    let model: Option<String> = serde_json::from_str::<serde_json::Value>(&body)
        .ok()
        .and_then(|v| {
            let id = v["data"].get(0)?["id"].as_str()?;
            Some(id.to_string())
        });
    (true, model)
}

#[cfg(test)]
mod tests {
    use super::models_url;

    #[test]
    fn models_url_handles_v1_suffix() {
        assert_eq!(models_url("http://h:30123/v1"), "http://h:30123/v1/models");
        assert_eq!(models_url("http://h:30123/v1/"), "http://h:30123/v1/models");
        assert_eq!(models_url("http://h:8080"), "http://h:8080/v1/models");
    }
}
