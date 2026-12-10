//! Uygulama güncellemesi: GitHub'daki son sürümü denetler, kurulum dosyasını indirip SHA-256 ile doğrular.
//! Kurulumu çalıştırmak (ve uygulamayı kapatmak) masaüstü katmanının işidir.

use crate::util::{AppError, Result};
use futures_util::StreamExt;
use serde::Serialize;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::time::Duration;

pub const REPO: &str = "emrebayrakk/grabbit";

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateInfo {
    pub version: String,
    /// Uygulamanın dilindeki sürüm notu maddeleri
    pub notes: Vec<String>,
    pub page: String,
    pub asset_name: String,
    pub asset_url: String,
    pub size: u64,
    pub sha256: Option<String>,
}

/// "3.0.10" > "3.0.9"; baştaki "v" ve "-beta" gibi ekler yoksayılır.
pub fn is_newer(candidate: &str, current: &str) -> bool {
    fn parts(v: &str) -> Vec<u64> {
        v.trim().trim_start_matches(['v', 'V']).split(['-', '+']).next().unwrap_or("").split('.').map(|p| p.parse().unwrap_or(0)).collect()
    }
    let (a, b) = (parts(candidate), parts(current));
    for i in 0..a.len().max(b.len()) {
        let (x, y) = (a.get(i).copied().unwrap_or(0), b.get(i).copied().unwrap_or(0));
        if x != y {
            return x > y;
        }
    }
    false
}

/// Sürüm notlarından istenen dilin maddeleri. Notlar "### 🇬🇧 …" / "### 🇹🇷 …" başlıklarıyla bölünür;
/// dil bölümü yoksa İngilizce, o da yoksa tüm maddeler.
pub fn notes_for(body: &str, lang: &str) -> Vec<String> {
    let flag = |l: &str| match l {
        "tr" => "🇹🇷",
        "de" => "🇩🇪",
        "es" => "🇪🇸",
        "fr" => "🇫🇷",
        "ru" => "🇷🇺",
        _ => "🇬🇧",
    };
    let section = |f: &str| -> Vec<String> {
        let mut inside = false;
        let mut out = vec![];
        for line in body.lines() {
            let l = line.trim();
            if l.starts_with('#') {
                inside = l.contains(f);
                continue;
            }
            if inside {
                if let Some(item) = l.strip_prefix("- ").or_else(|| l.strip_prefix("* ")) {
                    out.push(clean_md(item));
                }
            }
        }
        out
    };
    let mut notes = section(flag(lang));
    if notes.is_empty() {
        notes = section("🇬🇧");
    }
    if notes.is_empty() {
        notes = body.lines().filter_map(|l| l.trim().strip_prefix("- ").map(clean_md)).collect();
    }
    notes.truncate(8);
    notes
}

/// Kalın/eğik/kod işaretlerini atar: arayüz düz metin gösterir.
fn clean_md(s: &str) -> String {
    s.replace("**", "").replace('`', "").trim().to_string()
}

fn client() -> reqwest::Client {
    reqwest::Client::builder()
        .user_agent(concat!("Grabbit-Updater/", env!("CARGO_PKG_VERSION")))
        .connect_timeout(Duration::from_secs(15))
        .build()
        .unwrap_or_default()
}

/// Kurulum dosyası: "Grabbit_3.0.2_x64-setup.exe"
fn is_installer(name: &str) -> bool {
    let n = name.to_lowercase();
    n.starts_with("grabbit") && n.ends_with("-setup.exe") && n.contains("x64")
}

/// GitHub'daki son sürüm bundan yeniyse bilgilerini döner.
pub async fn check(current: &str, lang: &str) -> Result<Option<UpdateInfo>> {
    let url = std::env::var("GRABBIT_UPDATE_URL").unwrap_or_else(|_| format!("https://api.github.com/repos/{REPO}/releases/latest"));
    let res = client()
        .get(&url)
        .header("Accept", "application/vnd.github+json")
        .timeout(Duration::from_secs(20))
        .send()
        .await?;
    if !res.status().is_success() {
        return Err(AppError::http(res.status().as_u16()));
    }
    let rel: Value = serde_json::from_slice(&res.bytes().await?).map_err(|e| AppError::raw(e.to_string()))?;
    if rel["draft"].as_bool() == Some(true) || rel["prerelease"].as_bool() == Some(true) {
        return Ok(None);
    }
    let version = rel["tag_name"].as_str().unwrap_or("").trim_start_matches(['v', 'V']).to_string();
    if version.is_empty() || !is_newer(&version, current) {
        return Ok(None);
    }
    let Some(asset) = rel["assets"].as_array().into_iter().flatten().find(|a| is_installer(a["name"].as_str().unwrap_or(""))) else {
        return Ok(None); // dosyalar henüz yüklenmedi
    };
    let sha256 = asset["digest"].as_str().and_then(|d| d.strip_prefix("sha256:")).map(|h| h.to_lowercase());
    Ok(Some(UpdateInfo {
        version,
        notes: notes_for(rel["body"].as_str().unwrap_or(""), lang),
        page: rel["html_url"].as_str().unwrap_or("").to_string(),
        asset_name: asset["name"].as_str().unwrap_or("").to_string(),
        asset_url: asset["browser_download_url"].as_str().unwrap_or("").to_string(),
        size: asset["size"].as_u64().unwrap_or(0),
        sha256,
    }))
}

fn file_sha256(path: &Path) -> std::io::Result<String> {
    let mut f = std::fs::File::open(path)?;
    let mut h = Sha256::new();
    std::io::copy(&mut f, &mut h)?;
    Ok(hex::encode(h.finalize()))
}

/// Kurulum dosyasını `dir` içine indirir ve doğrular. İlerleme: (inen, toplam).
/// Aynı dosya daha önce eksiksiz indiyse yeniden indirilmez.
pub async fn download(info: &UpdateInfo, dir: &Path, progress: impl Fn(u64, u64)) -> Result<PathBuf> {
    if !info.asset_url.starts_with("https://") && std::env::var("GRABBIT_UPDATE_URL").is_err() {
        return Err(AppError::raw("insecure update url"));
    }
    tokio::fs::create_dir_all(dir).await?;
    let name = info.asset_name.replace(['/', '\\'], "_");
    let out = dir.join(&name);
    let verify = |p: PathBuf| {
        let expected = info.sha256.clone();
        let size = info.size;
        async move {
            tokio::task::spawn_blocking(move || -> bool {
                let len = std::fs::metadata(&p).map(|m| m.len()).unwrap_or(0);
                if len == 0 || (size > 0 && len != size) {
                    return false;
                }
                match expected {
                    Some(e) => file_sha256(&p).map(|h| h == e).unwrap_or(false),
                    None => true,
                }
            })
            .await
            .unwrap_or(false)
        }
    };
    if verify(out.clone()).await {
        progress(info.size, info.size);
        return Ok(out);
    }
    let part = dir.join(format!("{name}.part"));
    let res = client().get(&info.asset_url).send().await?;
    if !res.status().is_success() {
        return Err(AppError::http(res.status().as_u16()));
    }
    let total = res.content_length().unwrap_or(info.size);
    let mut file = tokio::io::BufWriter::new(tokio::fs::File::create(&part).await?);
    let mut got = 0u64;
    let mut stream = res.bytes_stream();
    while let Some(chunk) = tokio::time::timeout(Duration::from_secs(60), stream.next()).await.map_err(|_| AppError::new("err.slowServer"))? {
        let chunk = chunk?;
        got += chunk.len() as u64;
        tokio::io::AsyncWriteExt::write_all(&mut file, &chunk).await?;
        progress(got, total);
    }
    tokio::io::AsyncWriteExt::flush(&mut file).await?;
    drop(file);
    if !verify(part.clone()).await {
        let _ = tokio::fs::remove_file(&part).await;
        return Err(AppError::new("update.errVerify"));
    }
    let _ = tokio::fs::remove_file(&out).await;
    tokio::fs::rename(&part, &out).await?;
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions() {
        assert!(is_newer("3.0.3", "3.0.2"));
        assert!(is_newer("v3.1.0", "3.0.9"));
        assert!(is_newer("3.0.10", "3.0.9"));
        assert!(!is_newer("3.0.2", "3.0.2"));
        assert!(!is_newer("3.0.1", "3.0.2"));
        assert!(!is_newer("2.9.9", "3.0.0"));
    }

    #[test]
    fn notes_by_language() {
        let body = "## Download\n- `x.exe`\n### 🇬🇧 Fixed\n- **Audio** only issue\n### 🇹🇷 Düzeltildi\n- Yalnızca **ses** sorunu\n- İkinci madde\n> not";
        assert_eq!(notes_for(body, "tr"), vec!["Yalnızca ses sorunu", "İkinci madde"]);
        assert_eq!(notes_for(body, "en"), vec!["Audio only issue"]);
        assert_eq!(notes_for(body, "de"), vec!["Audio only issue"]);
    }

    #[test]
    fn installer_name() {
        assert!(is_installer("Grabbit_3.0.2_x64-setup.exe"));
        assert!(!is_installer("grabbit-extension-2.1.2.zip"));
    }
}
