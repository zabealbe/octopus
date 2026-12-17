//! Updating the Mac app and the AppImage in the background from the latest GitHub release; the next launch runs the
//! update. An update installs only under both of its signatures: the updater's own, and the ML-DSA-65 one.

use std::path::PathBuf;
use std::sync::Arc;

use anyhow::Context;
use octopus_shell::ui::UiStore;
use serde_json::Value;
use tauri::{AppHandle, Runtime};
use tauri_plugin_updater::UpdaterExt;

/// The ML-DSA-65 signature `release` lists beside the updater's own `signature`.
fn second_signature<'a>(release: &'a Value, signature: &str) -> Option<&'a str> {
    let mut builds = release["platforms"].as_object()?.values();
    builds.find(|build| build["signature"] == signature)?["ml_dsa_65"].as_str()
}

async fn update<R: Runtime>(app: &AppHandle<R>) -> anyhow::Result<()> {
    let Some(update) = app.updater()?.check().await? else { return Ok(()) };
    let signature =
        second_signature(&update.raw_json, &update.signature).context("the release carries no ML-DSA-65 signature")?;
    let downloaded = update.download(|_, _| {}, || {}).await?;
    octopus_release::verify(octopus_release::KEY, &update.version, &downloaded, signature)?;
    Ok(update.install(downloaded)?)
}

/// Checks for a newer release and installs it over `installed`, reporting a failure in the window.
pub fn start<R: Runtime>(app: &AppHandle<R>, ui: Arc<UiStore>, installed: PathBuf) {
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        if let Err(error) = update(&app).await {
            ui.report(format!("update {}: {error:#}", installed.display()));
        }
    });
}
