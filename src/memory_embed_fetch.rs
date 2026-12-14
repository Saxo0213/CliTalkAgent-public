use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

pub const REPO: &str = "intfloat/multilingual-e5-small";
pub const REVISION: &str = "614241f622f53c4eeff9890bdc4f31cfecc418b3";
const FOLDER: &str = "models--intfloat--multilingual-e5-small";

pub const SUPPORT_FILES: [&str; 4] = [
    "config.json",
    "tokenizer.json",
    "special_tokens_map.json",
    "tokenizer_config.json",
];

/// 通用 fp32 onnx：沒有設定 `embedModelFile`、快取裡也沒有任何 onnx 時下載這一個。
pub const DEFAULT_ONNX: &str = "onnx/model.onnx";

/// 需下載的檔案清單：4 個支援檔加指定的 onnx 檔。
fn download_list(onnx: &str) -> [&str; 5] {
    [
        SUPPORT_FILES[0],
        SUPPORT_FILES[1],
        SUPPORT_FILES[2],
        SUPPORT_FILES[3],
        onnx,
    ]
}

/// onnx 檔是否為動態量化版（檔名含 `qint8`、`quint8` 或 `quantized`）。
pub fn is_quantized(onnx: &str) -> bool {
    let name = onnx.to_ascii_lowercase();
    name.contains("qint8") || name.contains("quint8") || name.contains("quantized")
}

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const READ_TIMEOUT: Duration = Duration::from_secs(30);
const WRITE_TIMEOUT: Duration = Duration::from_secs(10);
const PER_FILE_WALL: Duration = Duration::from_secs(600);
const CHUNK: usize = 256 * 1024;

fn repo_dir(cache_dir: &Path) -> PathBuf {
    cache_dir.join(FOLDER)
}

/// 回傳 snapshot 目錄：`<cache>/<folder>/snapshots/<rev>`。
pub fn snapshot_dir(cache_dir: &Path) -> PathBuf {
    repo_dir(cache_dir).join("snapshots").join(REVISION)
}

fn blobs_dir(cache_dir: &Path) -> PathBuf {
    repo_dir(cache_dir).join("blobs")
}

/// 回傳 blob 檔路徑：`<cache>/<folder>/blobs/<etag>`。
pub fn blob_path(cache_dir: &Path, etag: &str) -> PathBuf {
    blobs_dir(cache_dir).join(etag)
}

/// 回傳 snapshot 內某相對檔（如 `onnx/model.onnx`）的路徑。
pub fn snapshot_file(cache_dir: &Path, rel: &str) -> PathBuf {
    let mut p = snapshot_dir(cache_dir);
    for seg in rel.split('/') {
        p.push(seg);
    }
    p
}

/// 組出 resolve URL：`{endpoint}/{repo}/resolve/{rev}/{filename}`。
pub fn resolve_url(filename: &str) -> String {
    format!("https://huggingface.co/{REPO}/resolve/{REVISION}/{filename}")
}

/// 單一 snapshot 檔是否存在且非空；跟隨符號連結，斷掉的連結視為缺。
fn file_present(cache_dir: &Path, rel: &str) -> bool {
    std::fs::metadata(snapshot_file(cache_dir, rel))
        .map(|m| m.is_file() && m.len() > 0)
        .unwrap_or(false)
}

/// 4 個支援檔是否都在。
fn support_files_present(cache_dir: &Path) -> bool {
    SUPPORT_FILES.iter().all(|rel| file_present(cache_dir, rel))
}

/// 模型可用的完整性檢查：4 個支援檔齊全，且指定的 onnx 檔在場。
pub fn is_complete(cache_dir: &Path, onnx: &str) -> bool {
    support_files_present(cache_dir) && file_present(cache_dir, onnx)
}

/// 快取 snapshot 的 `onnx/` 底下已有的 onnx 檔（相對路徑，依名稱排序）；支援檔不齊時回空清單。
pub fn cached_onnx_files(cache_dir: &Path) -> Vec<String> {
    if !support_files_present(cache_dir) {
        return Vec::new();
    }
    let Ok(entries) = std::fs::read_dir(snapshot_dir(cache_dir).join("onnx")) else {
        return Vec::new();
    };
    let mut files: Vec<String> = entries
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .filter(|name| name.ends_with(".onnx"))
        .map(|name| format!("onnx/{name}"))
        .filter(|rel| file_present(cache_dir, rel))
        .collect();
    files.sort();
    files
}

/// 從回應標頭取 etag：優先 `x-linked-etag`，其次 `etag`；去除包裹引號。
pub fn etag_from_header(x_linked: Option<&str>, etag: Option<&str>) -> Option<String> {
    let raw = x_linked.or(etag)?;
    let cleaned = raw.trim().trim_matches('"').trim();
    if cleaned.is_empty() {
        None
    } else {
        Some(cleaned.to_string())
    }
}

/// 從重導 `Location` URL 的 query 取 `etag=%22...%22` 的值。
pub fn etag_from_location(location: &str) -> Option<String> {
    let query = location.split_once('?').map(|(_, q)| q).unwrap_or(location);
    for part in query.split('&') {
        if let Some(v) = part.strip_prefix("etag=") {
            let v = v.replace("%22", "").replace('"', "");
            let v = v.trim();
            if !v.is_empty() {
                return Some(v.to_string());
            }
        }
    }
    None
}

/// etag 是否為 sha256（64 位十六進位）；只有這種才做內容雜湊驗證。
fn is_sha256_etag(etag: &str) -> bool {
    etag.len() == 64 && etag.bytes().all(|b| b.is_ascii_hexdigit())
}

/// 串流計算檔案 sha256（1MB 一讀），回小寫十六進位字串。
fn file_sha256_hex(path: &Path) -> Result<String, String> {
    use sha2::{Digest, Sha256};
    let mut f = std::fs::File::open(path).map_err(|e| format!("開啟失敗：{e}"))?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 1024 * 1024];
    loop {
        let n = f.read(&mut buf).map_err(|e| format!("讀取失敗：{e}"))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(64);
    for b in digest {
        hex.push_str(&format!("{b:02x}"));
    }
    Ok(hex)
}

/// 建立不跟隨重導的 agent，用於讀取 etag。
fn metadata_agent() -> ureq::Agent {
    ureq::builder()
        .timeout_connect(CONNECT_TIMEOUT)
        .timeout_read(READ_TIMEOUT)
        .timeout_write(WRITE_TIMEOUT)
        .redirects(0)
        .build()
}

/// 建立跟隨重導（最多 5 次）的 agent，用於下載位元組。
fn download_agent() -> ureq::Agent {
    ureq::builder()
        .timeout_connect(CONNECT_TIMEOUT)
        .timeout_read(READ_TIMEOUT)
        .timeout_write(WRITE_TIMEOUT)
        .redirects(5)
        .build()
}

/// 以不重導、Range 0-0 的探測請求取某檔的 etag（作為 blob 檔名）；失敗回 `Err`。
fn fetch_etag(agent: &ureq::Agent, filename: &str) -> Result<String, String> {
    let url = resolve_url(filename);
    let resp = agent
        .get(&url)
        .set("Range", "bytes=0-0")
        .timeout(READ_TIMEOUT)
        .call()
        .map_err(|_| "etag 探測失敗（連線／逾時）".to_string())?;
    if let Some(e) = etag_from_header(resp.header("x-linked-etag"), resp.header("etag")) {
        return Ok(e);
    }
    if let Some(loc) = resp.header("location") {
        if let Some(e) = etag_from_location(loc) {
            return Ok(e);
        }
    }
    Err("回應缺 etag 標頭".to_string())
}

/// 把 blob 放進 snapshot：依序嘗試 symlink、硬連結、複製。
fn place_pointer(blob: &Path, pointer: &Path) -> Result<(), String> {
    if let Some(parent) = pointer.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("建 snapshot 目錄失敗：{e}"))?;
    }
    if pointer.exists() {
        return Ok(());
    }
    #[cfg(windows)]
    {
        if std::os::windows::fs::symlink_file(blob, pointer).is_ok() {
            return Ok(());
        }
    }
    #[cfg(unix)]
    {
        if std::os::unix::fs::symlink(blob, pointer).is_ok() {
            return Ok(());
        }
    }
    if std::fs::hard_link(blob, pointer).is_ok() {
        return Ok(());
    }
    std::fs::copy(blob, pointer)
        .map(|_| ())
        .map_err(|e| format!("放置 snapshot 檔失敗：{e}"))
}

/// 下載單一檔的位元組到 `blob`（支援 `.part` 續傳），完成後在 etag 為 sha256 時驗證雜湊。
fn download_blob<F: FnMut(String)>(
    agent: &ureq::Agent,
    filename: &str,
    etag: &str,
    blob: &Path,
    on_event: &mut F,
) -> Result<(), String> {
    if blob.is_file() {
        if !is_sha256_etag(etag) || file_sha256_hex(blob)?.eq_ignore_ascii_case(etag) {
            return Ok(());
        }
        let _ = std::fs::remove_file(blob);
    }
    if let Some(parent) = blob.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("建 blobs 目錄失敗：{e}"))?;
    }

    let part = blob.with_extension("part");
    let mut start: u64 = std::fs::metadata(&part).map(|m| m.len()).unwrap_or(0);

    let url = resolve_url(filename);
    let resp = agent
        .get(&url)
        .set("Range", &format!("bytes={start}-"))
        .timeout(PER_FILE_WALL)
        .call()
        .map_err(|_| "下載連線失敗（逾時／網路）".to_string())?;

    let mut file = if resp.status() == 206 && start > 0 {
        std::fs::OpenOptions::new()
            .append(true)
            .open(&part)
            .map_err(|e| format!("開啟續傳檔失敗：{e}"))?
    } else {
        start = 0;
        std::fs::File::create(&part).map_err(|e| format!("建立下載檔失敗：{e}"))?
    };

    let mut reader = resp.into_reader();
    let mut buf = vec![0u8; CHUNK];
    let mut done: u64 = start;
    let mut last_report = Instant::now();
    let started = Instant::now();
    loop {
        if started.elapsed() > PER_FILE_WALL {
            return Err(format!(
                "{filename} 下載逾時（>{}s），已保留半成品待續傳",
                PER_FILE_WALL.as_secs()
            ));
        }
        let n = reader
            .read(&mut buf)
            .map_err(|_| format!("{filename} 讀取中斷／逾時，已保留半成品待續傳"))?;
        if n == 0 {
            break;
        }
        file.write_all(&buf[..n])
            .map_err(|e| format!("寫入失敗：{e}"))?;
        done += n as u64;
        if last_report.elapsed() > Duration::from_secs(5) {
            on_event(format!(
                "embed-download: {filename} … {} MB",
                done / (1024 * 1024)
            ));
            last_report = Instant::now();
        }
    }
    file.flush().map_err(|e| format!("flush 失敗：{e}"))?;
    drop(file);

    if is_sha256_etag(etag) {
        let got = file_sha256_hex(&part)?;
        if !got.eq_ignore_ascii_case(etag) {
            let _ = std::fs::remove_file(&part);
            return Err(format!("{filename} sha256 不符（檔案毀損），已丟棄重下"));
        }
    }
    std::fs::rename(&part, blob).map_err(|e| format!("完成命名失敗：{e}"))?;
    Ok(())
}

/// 下載所有缺少的檔，寫成 hf-hub 佈局（blobs、snapshot pointer、refs/main）。
/// 逾時或網路失敗時回 `Err(String)`，並保留 `.part` 半成品供下次續傳。
pub fn download_missing<F: FnMut(String)>(
    cache_dir: &Path,
    onnx: &str,
    mut on_event: F,
) -> Result<(), String> {
    let meta_agent = metadata_agent();
    let dl_agent = download_agent();

    for rel in download_list(onnx) {
        let pointer = snapshot_file(cache_dir, rel);
        if file_present(cache_dir, rel) {
            continue;
        }
        on_event(format!("embed-download: 取得 {rel} …"));
        let etag = fetch_etag(&meta_agent, rel)?;
        let blob = blob_path(cache_dir, &etag);
        download_blob(&dl_agent, rel, &etag, &blob, &mut on_event)?;
        place_pointer(&blob, &pointer)?;
    }

    let ref_path = repo_dir(cache_dir).join("refs").join("main");
    if let Some(parent) = ref_path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let _ = std::fs::write(&ref_path, REVISION);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_url_matches_hf_layout() {
        assert_eq!(
            resolve_url("onnx/model.onnx"),
            "https://huggingface.co/intfloat/multilingual-e5-small/resolve/614241f622f53c4eeff9890bdc4f31cfecc418b3/onnx/model.onnx"
        );
    }

    #[test]
    fn snapshot_and_blob_paths() {
        let cache = Path::new("C:/x/models");
        let snap = snapshot_file(cache, "onnx/model.onnx");
        assert!(snap.ends_with("models--intfloat--multilingual-e5-small/snapshots/614241f622f53c4eeff9890bdc4f31cfecc418b3/onnx/model.onnx"));
        let blob = blob_path(cache, "deadbeef");
        assert!(blob.ends_with("models--intfloat--multilingual-e5-small/blobs/deadbeef"));
    }

    #[test]
    fn etag_from_x_linked_header_strips_quotes() {
        assert_eq!(
            etag_from_header(Some("\"abc123\""), None).as_deref(),
            Some("abc123")
        );
        assert_eq!(
            etag_from_header(Some("linked"), Some("plain")).as_deref(),
            Some("linked")
        );
        assert_eq!(
            etag_from_header(None, Some("\"only\"")).as_deref(),
            Some("only")
        );
        assert_eq!(etag_from_header(None, None), None);
    }

    #[test]
    fn etag_from_location_query_percent22() {
        let loc =
            "https://cdn-lfs.hf.co/repo/aa?response-content-type=x&etag=%22ca456c06%22&Expires=1";
        assert_eq!(etag_from_location(loc).as_deref(), Some("ca456c06"));
        let loc2 = "https://x/y?etag=\"plainhash\"";
        assert_eq!(etag_from_location(loc2).as_deref(), Some("plainhash"));
        assert_eq!(etag_from_location("https://x/y?foo=bar"), None);
    }

    #[test]
    fn sha256_etag_detection() {
        assert!(is_sha256_etag(
            "ca456c06b3a9505ddfd9131408916dd79290368331e7d76bb621f1cba6bc8665"
        ));
        assert!(!is_sha256_etag("shorthash"));
        assert!(!is_sha256_etag("g".repeat(64).as_str()));
    }

    #[test]
    fn is_complete_false_on_empty_dir() {
        let dir =
            std::env::temp_dir().join(format!("clitalk-embed-fetch-empty-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        assert!(!is_complete(&dir, DEFAULT_ONNX));
        assert!(cached_onnx_files(&dir).is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn is_complete_checks_the_requested_onnx_file() {
        let dir =
            std::env::temp_dir().join(format!("clitalk-embed-fetch-onnx-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let write = |rel: &str| {
            let p = snapshot_file(&dir, rel);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(&p, b"content").unwrap();
        };
        for rel in SUPPORT_FILES {
            write(rel);
        }
        let custom = "onnx/model_custom_qint8.onnx";
        assert!(!is_complete(&dir, DEFAULT_ONNX));
        assert!(cached_onnx_files(&dir).is_empty());

        write(custom);
        assert!(is_complete(&dir, custom));
        assert!(!is_complete(&dir, DEFAULT_ONNX));
        assert_eq!(cached_onnx_files(&dir), vec![custom.to_string()]);

        write(DEFAULT_ONNX);
        assert!(is_complete(&dir, DEFAULT_ONNX));
        assert_eq!(
            cached_onnx_files(&dir),
            vec![DEFAULT_ONNX.to_string(), custom.to_string()]
        );

        std::fs::remove_file(snapshot_file(&dir, "config.json")).unwrap();
        assert!(!is_complete(&dir, custom));
        assert!(cached_onnx_files(&dir).is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn quantized_files_are_recognised_by_name() {
        assert!(is_quantized("onnx/model_qint8_arm64.onnx"));
        assert!(is_quantized("onnx/model_quantized.onnx"));
        assert!(!is_quantized(DEFAULT_ONNX));
    }

    #[cfg(windows)]
    #[test]
    fn is_complete_accepts_symlink_snapshot_entry() {
        let dir =
            std::env::temp_dir().join(format!("clitalk-embed-fetch-sym-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        for rel in [
            "config.json",
            "tokenizer.json",
            "special_tokens_map.json",
            "tokenizer_config.json",
        ] {
            let p = snapshot_file(&dir, rel);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(&p, b"x").unwrap();
        }
        let blob = blob_path(&dir, "fakeetag");
        std::fs::create_dir_all(blob.parent().unwrap()).unwrap();
        std::fs::write(&blob, b"onnxbytes").unwrap();
        let ptr = snapshot_file(&dir, "onnx/model.onnx");
        std::fs::create_dir_all(ptr.parent().unwrap()).unwrap();
        if std::os::windows::fs::symlink_file(&blob, &ptr).is_ok() {
            assert!(
                is_complete(&dir, DEFAULT_ONNX),
                "symlink snapshot entry should count as present"
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn place_pointer_makes_readable_entry() {
        let dir =
            std::env::temp_dir().join(format!("clitalk-embed-fetch-ptr-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let blob = blob_path(&dir, "etaghash");
        std::fs::create_dir_all(blob.parent().unwrap()).unwrap();
        std::fs::write(&blob, b"payload").unwrap();
        let ptr = snapshot_file(&dir, "onnx/model.onnx");
        place_pointer(&blob, &ptr).unwrap();
        assert_eq!(std::fs::read(&ptr).unwrap(), b"payload");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
