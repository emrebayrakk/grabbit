//! Uygulama güncellemesi (masaüstü tarafı): düzenli denetim, bildirim, kurulumu indirip çalıştırma.
//! Kurulum "/P /R /UPDATE" ile çalışır: ilerleme çubuğu gösterir, bitince Grabbit'i yeniden açar.

use crate::app::{self, AppState};
use grabbit_core::i18n::{self, t};
use grabbit_core::update::{self, UpdateInfo};
use serde_json::{json, Value};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::Duration;

pub const CURRENT: &str = env!("CARGO_PKG_VERSION");
const EVERY: Duration = Duration::from_secs(12 * 3600);

#[derive(Default)]
pub struct UpdateState {
    pub available: Mutex<Option<UpdateInfo>>,
    /// Bildirimi gösterilen sürüm (aynı sürüm için tekrar bildirim yok)
    notified: Mutex<String>,
    installing: AtomicBool,
    pub last_error: Mutex<Option<String>>,
}

pub fn payload(app: &AppState) -> Value {
    let u = &app.update;
    json!({
        "current": CURRENT,
        "available": *u.available.lock().unwrap(),
        "installing": u.installing.load(Ordering::SeqCst),
        "error": *u.last_error.lock().unwrap(),
    })
}

fn push(app: &AppState) {
    app::broadcast(app, "update", payload(app));
}

/// Açılıştan kısa süre sonra ve sonra 12 saatte bir denetler (ayar kapalıysa denetlemez).
pub fn start(app: &AppState) {
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        tokio::time::sleep(Duration::from_secs(20)).await;
        loop {
            if app.m.settings().auto_update {
                let _ = check(&app).await;
            }
            tokio::time::sleep(EVERY).await;
        }
    });
}

/// GitHub'daki son sürümü denetler; yeni sürüm varsa arayüze ve (bir kez) bildirim olarak duyurur.
pub async fn check(app: &AppState) -> Result<Option<UpdateInfo>, String> {
    let res = update::check(CURRENT, i18n::lang()).await;
    let found = match res {
        Ok(f) => {
            *app.update.last_error.lock().unwrap() = None;
            f
        }
        Err(e) => {
            let msg = e.message();
            *app.update.last_error.lock().unwrap() = Some(msg.clone());
            push(app);
            return Err(msg);
        }
    };
    *app.update.available.lock().unwrap() = found.clone();
    push(app);
    if let Some(info) = &found {
        let first = {
            let mut n = app.update.notified.lock().unwrap();
            let first = *n != info.version;
            *n = info.version.clone();
            first
        };
        if first && app.m.settings().notifications {
            let a = app.clone();
            crate::notify::show(
                &app.handle.config().identifier,
                &t("update.title", &json!({ "version": info.version })),
                &t("update.notifyBody", &Value::Null),
                Some(Box::new(move || {
                    app::show_main(&a.handle);
                    app::send_main(&a, "update-open", Value::Null);
                })),
            );
        }
    }
    Ok(found)
}

/// Kurulumu indirir, doğrular, çalıştırır ve uygulamayı kapatır (indirmeler kaydedilir, açılışta sürer).
pub async fn install(app: &AppState) -> Result<(), String> {
    let info = match app.update.available.lock().unwrap().clone() {
        Some(i) => i,
        None => return Err(t("update.none", &Value::Null)),
    };
    if app.update.installing.swap(true, Ordering::SeqCst) {
        return Ok(());
    }
    push(app);
    let dir = std::env::temp_dir().join("Grabbit-update");
    let a = app.clone();
    let last = Mutex::new(std::time::Instant::now() - Duration::from_secs(1));
    let res = update::download(&info, &dir, move |got, total| {
        // Arayüze en fazla saniyede ~8 kez
        let mut l = last.lock().unwrap();
        if l.elapsed() >= Duration::from_millis(120) || got >= total {
            *l = std::time::Instant::now();
            app::broadcast(&a, "update-progress", json!({ "received": got, "total": total }));
        }
    })
    .await;
    let path = match res {
        Ok(p) => p,
        Err(e) => {
            app.update.installing.store(false, Ordering::SeqCst);
            let msg = e.message();
            *app.update.last_error.lock().unwrap() = Some(msg.clone());
            push(app);
            return Err(msg);
        }
    };
    app::broadcast(app, "update-progress", json!({ "phase": "launching" }));
    let mut cmd = std::process::Command::new(&path);
    cmd.args(["/P", "/R", "/UPDATE"]);
    // Özel veri klasörüyle çalışıyorsa güncellemeden sonra da onunla açılsın (kurulum /ARGS'ı uygulamaya geçirir)
    if let Some(d) = app::custom_data_dir() {
        cmd.arg("/ARGS").arg(format!("--data={}", d.display()));
    }
    if let Err(e) = cmd.spawn() {
        app.update.installing.store(false, Ordering::SeqCst);
        let msg = t("update.errLaunch", &json!({ "detail": e.to_string() }));
        *app.update.last_error.lock().unwrap() = Some(msg.clone());
        push(app);
        return Err(msg);
    }
    // Kurulum çalışan Grabbit'i kapatmayı bekler: indirmeleri kaydedip çık
    app::quit(app);
    Ok(())
}
