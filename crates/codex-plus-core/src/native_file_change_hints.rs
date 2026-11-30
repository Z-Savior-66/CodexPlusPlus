use std::path::PathBuf;
use std::time::{Duration, SystemTime};

use tokio::sync::watch;

use crate::{bridge, cdp, settings::SettingsStore};

const SYNC_INTERVAL: Duration = Duration::from_secs(2);
const INSTALL: &str = concat!(
    "(",
    include_str!("../../../assets/inject/native-file-change-hints.js"),
    ")(true)"
);
const RESTORE: &str = "globalThis.__codexPlusSyncNativeFileChangeHints?.(false)";

#[derive(PartialEq)]
enum SettingsRevision {
    Missing,
    Present(SystemTime, u64),
}

// 多开 worker 可在另一个进程中，直接观察实例的设置文件。功能关闭时无需连接 CDP。
struct Preference {
    path: PathBuf,
    store: SettingsStore,
    revision: Option<SettingsRevision>,
    enabled: bool,
}

impl Preference {
    fn enabled(&mut self) -> bool {
        let revision = match std::fs::metadata(&self.path) {
            Ok(metadata) => {
                let Ok(modified) = metadata.modified() else {
                    return self.enabled;
                };
                SettingsRevision::Present(modified, metadata.len())
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                SettingsRevision::Missing
            }
            Err(_) => return self.enabled,
        };
        if self.revision.as_ref() != Some(&revision)
            && let Ok(enabled) = self.store.native_file_change_hints_enabled()
        {
            self.revision = Some(revision);
            self.enabled = enabled;
        }
        self.enabled
    }
}

pub(crate) async fn supervise(debug_port: u16, path: PathBuf, mut stop: watch::Receiver<bool>) {
    let mut preference = Preference {
        store: SettingsStore::new(path.clone()),
        path,
        revision: None,
        enabled: false,
    };
    let mut browser_id = None;
    let mut current_target: Option<String> = None;
    tokio::select! {
        biased;
        _ = stop.wait_for(|stop| *stop) => {}
        _ = async {
            loop {
                if preference.enabled() {
                    if let Ok(id) = cdp::browser_identity(debug_port).await.and_then(|browser| browser.browser_id()) {
                        // 页面可以重载或重建；复用端口的另一个进程不属于这次启动。
                        if browser_id.as_ref().is_some_and(|previous| previous != &id) {
                            break;
                        }
                        browser_id = Some(id);
                        if let Ok(targets) = cdp::list_targets(debug_port).await
                            && let Ok(target) = cdp::pick_injectable_codex_page_target(&targets)
                            && let Some(url) = target.web_socket_debugger_url
                        {
                            current_target = Some(url.clone());
                            let _ = bridge::run_periodic_evaluations(&url, SYNC_INTERVAL, || {
                                Ok(preference.enabled().then(|| INSTALL.to_owned()))
                            }).await;
                            if !preference.enabled() {
                                restore(&url).await;
                                current_target = None;
                            }
                        }
                    }
                } else if let Some(url) = current_target.as_deref() {
                    restore(url).await;
                    current_target = None;
                }
                tokio::time::sleep(SYNC_INTERVAL).await;
            }
        } => {}
    }
    if let Some(url) = current_target {
        restore(&url).await;
    }
}

async fn restore(url: &str) {
    let _ = tokio::time::timeout(
        Duration::from_secs(1),
        bridge::evaluate_script(url, RESTORE),
    )
    .await;
}
