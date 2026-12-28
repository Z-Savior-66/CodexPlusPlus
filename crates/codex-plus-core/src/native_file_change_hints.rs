use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::time::{Duration, SystemTime};

use futures_util::future::join_all;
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
#[derive(Default)]
struct Preference {
    revision: Option<(PathBuf, SettingsRevision)>,
    enabled: bool,
}

impl Preference {
    fn enabled(&mut self, path: PathBuf) -> bool {
        let revision = match std::fs::metadata(&path) {
            Ok(metadata) => {
                let Ok(modified) = metadata.modified() else {
                    return self.enabled;
                };
                SettingsRevision::Present(modified, metadata.len())
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => SettingsRevision::Missing,
            Err(_) => return self.enabled,
        };
        let revision = (path, revision);
        if self.revision.as_ref() != Some(&revision)
            && let Ok(enabled) =
                SettingsStore::new(revision.0.clone()).native_file_change_hints_enabled()
        {
            self.revision = Some(revision);
            self.enabled = enabled;
        }
        self.enabled
    }
}

// 断线不代表脚本已卸载，保留 URL 直到页面消失或明确还原成功。
#[derive(Default)]
struct Pages {
    browser_id: Option<String>,
    sessions: HashMap<String, Option<bridge::ScriptSession>>,
}

impl Pages {
    async fn sync(&mut self, port: u16, enabled: bool) -> anyhow::Result<bool> {
        if !enabled && self.sessions.is_empty() {
            return Ok(true);
        }
        let id = cdp::browser_identity(port).await?.browser_id()?;
        if self
            .browser_id
            .as_ref()
            .is_some_and(|previous| previous != &id)
        {
            // 端口已被另一个进程复用，不能向新实例发送安装或还原脚本。
            self.sessions.clear();
            return Ok(false);
        }
        self.browser_id = Some(id);
        self.sync_targets(&cdp::list_targets(port).await?, enabled)
            .await;
        Ok(true)
    }

    async fn sync_targets(&mut self, targets: &[cdp::CdpTarget], enabled: bool) {
        let mut urls: HashSet<_> = targets
            .iter()
            .filter(|target| {
                cdp::is_injectable_page_target(target)
                    && cdp::is_primary_codex_app_main_target(target)
            })
            .filter_map(|target| target.web_socket_debugger_url.clone())
            .collect();
        if urls.is_empty()
            && let Ok(target) = cdp::pick_injectable_codex_page_target(targets)
            && let Some(url) = target.web_socket_debugger_url
        {
            urls.insert(url);
        }
        self.sessions.retain(|url, _| urls.contains(url));
        if enabled {
            for url in urls {
                self.sessions.entry(url).or_default();
            }
        }
        let script = if enabled { INSTALL } else { RESTORE };
        join_all(self.sessions.iter_mut().map(|(url, slot)| async move {
            let run = async {
                let mut session = match slot.take() {
                    Some(session) => session,
                    None => bridge::ScriptSession::connect(url).await?,
                };
                session.evaluate(script).await?;
                anyhow::Ok(session)
            };
            *slot = tokio::time::timeout(Duration::from_secs(1), run)
                .await
                .ok()
                .and_then(Result::ok);
        }))
        .await;
        if !enabled {
            self.sessions.retain(|_, session| session.is_none());
        }
    }
}

pub(crate) async fn supervise(
    debug_port: u16,
    settings_path: impl Fn() -> Option<PathBuf>,
    mut stop: watch::Receiver<bool>,
) {
    let mut preference = Preference::default();
    let mut pages = Pages::default();
    let mut interval = tokio::time::interval(SYNC_INTERVAL);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    tokio::select! {
        biased;
        _ = stop.wait_for(|stop| *stop) => {}
        _ = async {
            loop {
                interval.tick().await;
                let enabled = settings_path().is_some_and(|path| preference.enabled(path));
                if let Ok(false) = pages.sync(debug_port, enabled).await {
                    break;
                }
            }
        } => {}
    }
    for _ in 0..2 {
        if pages.sessions.is_empty() {
            break;
        }
        let _ =
            tokio::time::timeout(Duration::from_millis(1500), pages.sync(debug_port, false)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::{SinkExt, StreamExt};
    use serde_json::{Value, json};
    use tokio::net::TcpListener;

    #[test]
    fn preference_follows_relocated_settings_even_with_matching_metadata() {
        let dir = tempfile::tempdir().unwrap();
        let first = dir.path().join("custom.json");
        let second = dir.path().join("settings.json");
        std::fs::write(&first, r#"{"codexAppNativeFileChangeHints":true }"#).unwrap();
        std::fs::write(&second, r#"{"codexAppNativeFileChangeHints":false}"#).unwrap();
        let modified = first.metadata().unwrap().modified().unwrap();
        std::fs::File::options()
            .write(true)
            .open(&second)
            .unwrap()
            .set_modified(modified)
            .unwrap();
        let mut preference = Preference::default();
        assert!(preference.enabled(first));
        assert!(!preference.enabled(second));
    }

    async fn mock_page(
        id: &str,
        installs: usize,
        fail_once: bool,
    ) -> (cdp::CdpTarget, tokio::task::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let target = cdp::CdpTarget {
            id: id.into(),
            target_type: "page".into(),
            title: "ChatGPT".into(),
            url: format!("app://-/index.html?initialRoute=/local/{id}"),
            web_socket_debugger_url: Some(format!("ws://{addr}/devtools/page/{id}")),
        };
        let server = tokio::spawn(async move {
            for attempt in 0..=usize::from(fail_once) {
                let (stream, _) = listener.accept().await.unwrap();
                let mut socket = tokio_tungstenite::accept_async(stream).await.unwrap();
                let count = if attempt == 0 { installs } else { 0 };
                for i in 0..=count {
                    let message = socket.next().await.unwrap().unwrap();
                    let request: Value = serde_json::from_str(message.to_text().unwrap()).unwrap();
                    assert_eq!(request["method"], "Runtime.evaluate");
                    assert_eq!(
                        request["params"]["expression"],
                        if i < count { INSTALL } else { RESTORE }
                    );
                    let ok = !(fail_once && attempt == 0 && i == count);
                    let response = json!({"id":request["id"], "result":{"result":{"value":ok}}});
                    socket.send(response.to_string().into()).await.unwrap();
                }
            }
        });
        (target, server)
    }

    #[tokio::test]
    async fn new_windows_join_and_only_failed_restores_retry() {
        let (first, a) = mock_page("a", 2, false).await;
        let (second, b) = mock_page("b", 1, true).await;
        let mut overlay = first.clone();
        overlay.url = "app://-/index.html?initialRoute=%2Favatar-overlay".into();
        overlay.web_socket_debugger_url = Some("ws://127.0.0.1:0/devtools/page/overlay".into());
        let mut pages = Pages::default();
        pages.sync_targets(std::slice::from_ref(&first), true).await;
        let targets = [first, second, overlay];
        pages.sync_targets(&targets, true).await;
        assert_eq!(pages.sessions.len(), 2);
        pages.sync_targets(&targets, false).await;
        assert_eq!(pages.sessions.len(), 1);
        pages.sync_targets(&targets, false).await;
        assert!(pages.sessions.is_empty());
        a.await.unwrap();
        b.await.unwrap();
    }
}
