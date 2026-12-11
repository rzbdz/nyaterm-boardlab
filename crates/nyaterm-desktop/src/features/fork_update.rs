//! This build's own update channel: GitHub releases of the fork.
//!
//! The upstream updater (see `features/update`) talks to a signed manifest at
//! `downloads.nyaterm.app`; this fork publishes none. Instead the desktop asks
//! `rzbdz/nyaterm-boardlab` for its newest release and, on Windows, stages that
//! release's portable zip over the install and relaunches — the ordinary client
//! update flow, done quietly at startup and available from the serial panel.
//!
//! It never interrupts: a check runs once a few seconds after startup, a failed
//! check only logs, and nothing installs without a person asking (or a setting).
//! The portable `.old` files the previous update left are removed at startup.

use std::path::PathBuf;

use gpui::Context;

use crate::features::NyaTermApp;

/// Where a downloaded, not yet applied update waits between runs.
fn staging_dir(runtime: &nyaterm_core::AppRuntime) -> PathBuf {
    runtime.cache_dir().join("fork-update")
}

impl NyaTermApp {
    /// Ask GitHub for the newest fork release shortly after startup. A ready
    /// update is not installed by itself; the serial panel shows it.
    pub(in crate::features) fn start_fork_update_check(&mut self, cx: &mut Context<Self>) {
        // The previous run may have installed over itself; its `.old` files are
        // free to remove now that they are not running.
        if let Some(dir) = nyaterm_updater::github::install_dir() {
            cx.background_executor()
                .spawn(async move {
                    nyaterm_updater::github::clean_backups(&dir);
                })
                .detach();
        }
        if !cfg!(target_os = "windows") {
            // First version: Windows portable only. The Linux packages have their
            // own channels (deb/rpm/AppImage) and are updated by the system.
            return;
        }
        let scheduler = self.blocking_jobs.clone();
        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(std::time::Duration::from_secs(8))
                .await;
            // A blocking HTTP client belongs on the blocking pool, never on the
            // async executor: a slow network must not stall other background work.
            let task = scheduler.submit_task("fork-update-check", |_| {
                nyaterm_updater::github::check(env!("CARGO_PKG_VERSION"))
            });
            let result = crate::features::runtime_jobs::await_blocking_job(task)
                .await
                .and_then(|result| result);
            let _ = this.update(cx, |this, cx| {
                match result {
                    Ok(Some(release)) => {
                        let version = release.version.clone();
                        this.fork_update = Some(ForkUpdateState::Available(release));
                        this.notify_background_operation(
                            "fork-update-available",
                            nyaterm_ui::notification::NyaNotificationKind::Success,
                            format!("nyaterm {version} 有新版本：串口面板里可以更新"),
                            cx,
                        );
                    }
                    Ok(None) => this.fork_update = Some(ForkUpdateState::UpToDate),
                    Err(error) => {
                        tracing::info!(%error, "fork update check failed");
                        this.fork_update = Some(ForkUpdateState::Unavailable);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Download and stage the available update, then relaunch into it. A person
    /// pressed the panel's button, so this may close the window at the end.
    pub(in crate::features) fn apply_fork_update(&mut self, cx: &mut Context<Self>) {
        let Some(ForkUpdateState::Available(release)) = self.fork_update.clone() else {
            return;
        };
        let Some(asset) = nyaterm_updater::github::platform_asset(&release).cloned() else {
            self.shell.set_status(format!(
                "这个平台暂时没有可安装的 {} 包：{}",
                release.version,
                nyaterm_updater::github::release_page()
            ));
            cx.notify();
            return;
        };
        let Some(install_dir) = nyaterm_updater::github::install_dir() else {
            self.shell.set_status("找不到自己的安装目录，不能就地更新".to_string());
            cx.notify();
            return;
        };
        let staging = staging_dir(&self.runtime);
        self.fork_update = Some(ForkUpdateState::Downloading(release.clone()));
        cx.notify();
        // Only the install directory outlives the download, and it is known here.
        let relaunch_dir = install_dir.clone();
        let scheduler = self.blocking_jobs.clone();
        cx.spawn(async move |this, cx| {
            let task = scheduler.submit_task("fork-update-download", move |_| {
                let archive = nyaterm_updater::github::download(&asset, &staging)?;
                // A release that ships SHA256SUMS is held to it; one that does
                // not is installed on its GitHub-asset size alone (the first
                // releases of the fork carried no checksum file).
                if let Some(sums) = nyaterm_updater::github::fetch_checksums(&release)? {
                    if let Some(expected) = nyaterm_updater::github::checksum_for(&sums, &asset.name) {
                        nyaterm_updater::github::verify_checksum(&archive, &expected)?;
                    } else {
                        tracing::warn!(name = %asset.name, "update archive is not listed in the release's SHA256SUMS");
                    }
                }
                nyaterm_updater::github::stage_over(&archive, &install_dir)?;
                Ok::<_, String>(archive)
            });
            let result = crate::features::runtime_jobs::await_blocking_job(task)
                .await
                .and_then(|result| result);
            let _ = this.update(cx, |this, cx| match result {
                Ok(archive) => {
                    let _ = std::fs::remove_file(&archive);
                    this.fork_update = Some(ForkUpdateState::Ready);
                    cx.notify();
                    // Close cleanly, then start the new image; the old one is gone
                    // by the time the new one reads its `.old` files.
                    this.relaunch_into_updated_install(&relaunch_dir, cx);
                }
                Err(error) => {
                    this.fork_update = Some(ForkUpdateState::Unavailable);
                    this.shell.set_status(format!("更新失败：{error}"));
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn relaunch_into_updated_install(&mut self, install_dir: &std::path::Path, cx: &mut Context<Self>) {
        if let Err(error) = nyaterm_updater::github::relaunch(install_dir) {
            self.shell.set_status(error);
            cx.notify();
            return;
        }
        cx.emit(crate::features::AppLifecycleEvent::ShutdownRequested);
    }
}

/// What the fork channel knows right now, for the panel.
#[derive(Clone)]
pub(in crate::features) enum ForkUpdateState {
    UpToDate,
    Available(nyaterm_updater::github::ForkRelease),
    Downloading(nyaterm_updater::github::ForkRelease),
    /// Staged over the install; the relaunch is already on its way, so the
    /// panel only ever needs the fact.
    Ready,
    /// A failed check is quiet in the panel; the reason is in the log or the
    /// status line, whichever asked.
    Unavailable,
}
