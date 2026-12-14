use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;
use std::time::Duration;

use fastembed::{
    InitOptionsUserDefined, Pooling, QuantizationMode, TextEmbedding, TokenizerFiles,
    UserDefinedEmbeddingModel,
};

use crate::config::RuntimeConfig;
use crate::memory_embed_fetch;
use crate::state::AppState;

pub const EMBED_DIM: usize = 384;

static MODEL: OnceLock<Option<Mutex<TextEmbedding>>> = OnceLock::new();

/// 從本地快取載入模型（冪等，只載一次，不使用網路）。
/// 成功回 `true`；缺檔或環境不支援時存 `None` 並回 `false`，不 panic。
pub fn init(cache_dir: &Path, onnx_rel: &str) -> bool {
    let slot = MODEL.get_or_init(|| {
        let _ = std::fs::create_dir_all(cache_dir);
        ensure_ort_dylib_path(cache_dir);
        load_local(cache_dir, onnx_rel).map(Mutex::new)
    });
    slot.is_some()
}

/// 從本地 snapshot 讀位元組建模型：載入指定的 onnx 檔（檔名是量化版就用動態量化），pooling 為 Mean。
/// 快取不完整或任一檔讀不到時回 `None`。
fn load_local(cache_dir: &Path, onnx_rel: &str) -> Option<TextEmbedding> {
    let read = |rel: &str| std::fs::read(memory_embed_fetch::snapshot_file(cache_dir, rel)).ok();

    if !memory_embed_fetch::is_complete(cache_dir, onnx_rel) {
        return None;
    }
    let quant_mode = if memory_embed_fetch::is_quantized(onnx_rel) {
        QuantizationMode::Dynamic
    } else {
        QuantizationMode::None
    };

    let onnx_file = read(onnx_rel)?;
    let tokenizer_files = TokenizerFiles {
        tokenizer_file: read("tokenizer.json")?,
        config_file: read("config.json")?,
        special_tokens_map_file: read("special_tokens_map.json")?,
        tokenizer_config_file: read("tokenizer_config.json")?,
    };
    let model = UserDefinedEmbeddingModel::new(onnx_file, tokenizer_files)
        .with_pooling(Pooling::Mean)
        .with_quantization(quant_mode);
    TextEmbedding::try_new_from_user_defined(model, InitOptionsUserDefined::new()).ok()
}

/// 若 `ORT_DYLIB_PATH` 未指向有效檔案，依序探測 exe 同目錄與模型快取目錄的 onnxruntime 動態庫，找到就設定該環境變數。
fn ensure_ort_dylib_path(cache_dir: &Path) {
    if std::env::var_os("ORT_DYLIB_PATH")
        .map(|p| Path::new(&p).exists())
        .unwrap_or(false)
    {
        return;
    }
    let dll = if cfg!(windows) {
        "onnxruntime.dll"
    } else if cfg!(target_os = "macos") {
        "libonnxruntime.dylib"
    } else {
        "libonnxruntime.so"
    };
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            candidates.push(dir.join(dll));
        }
    }
    candidates.push(cache_dir.join(dll));
    for cand in candidates {
        if cand.exists() {
            unsafe {
                std::env::set_var("ORT_DYLIB_PATH", &cand);
            }
            return;
        }
    }
}

/// 取回已載入的模型；未 init 或載入失敗時回 `None`。
fn model() -> Option<&'static Mutex<TextEmbedding>> {
    MODEL.get().and_then(|slot| slot.as_ref())
}

/// 嵌入一段加了前綴的文字；模型不可用時回 `None`。
fn embed_one(prefix: &str, text: &str) -> Option<Vec<f32>> {
    let mutex = model()?;
    let input = format!("{prefix}{text}");
    let mut guard = mutex.lock().unwrap_or_else(|p| p.into_inner());
    let mut out = guard.embed(vec![input], None).ok()?;
    if out.is_empty() {
        return None;
    }
    Some(out.remove(0))
}

/// 嵌入查詢文字（前綴 `query: `）；模型不可用時回 `None`。
pub fn embed_query(text: &str) -> Option<Vec<f32>> {
    embed_one("query: ", text)
}

/// 嵌入被檢索文本（前綴 `passage: `）；模型不可用時回 `None`。
pub fn embed_passage(text: &str) -> Option<Vec<f32>> {
    embed_one("passage: ", text)
}

/// 餘弦相似度；長度不一致或任一為零向量時回 0.0。
pub fn cosine(a: &[f32], b: &[f32]) -> f32 {
    if a.len() != b.len() {
        return 0.0;
    }
    let mut dot = 0.0f32;
    let mut na = 0.0f32;
    let mut nb = 0.0f32;
    for i in 0..a.len() {
        dot += a[i] * b[i];
        na += a[i] * a[i];
        nb += b[i] * b[i];
    }
    if na <= 0.0 || nb <= 0.0 {
        return 0.0;
    }
    dot / (na.sqrt() * nb.sqrt())
}

/// 向量轉 BLOB（f32 小端序連續位元組）。
pub fn vec_to_blob(v: &[f32]) -> Vec<u8> {
    let mut out = Vec::with_capacity(v.len() * 4);
    for f in v {
        out.extend_from_slice(&f.to_le_bytes());
    }
    out
}

/// BLOB 轉向量；長度非 4 的倍數時回 `None`。
pub fn blob_to_vec(blob: &[u8]) -> Option<Vec<f32>> {
    if blob.len() % 4 != 0 {
        return None;
    }
    let mut out = Vec::with_capacity(blob.len() / 4);
    for chunk in blob.chunks_exact(4) {
        out.push(f32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]));
    }
    Some(out)
}

/// 解析模型快取目錄：config 覆寫優先，其次 `<data_dir>/models`，最後 `./.clitalk-rust/models`。
fn resolve_cache_dir(config: &RuntimeConfig) -> PathBuf {
    if let Some(dir) = &config.embed_model_cache_dir {
        return PathBuf::from(dir);
    }
    let base = config
        .data_dir
        .clone()
        .unwrap_or_else(|| PathBuf::from(".clitalk-rust"));
    base.join("models")
}

/// 要載入的 onnx 檔：有設定 `embedModelFile` 就用設定值；沒設定時沿用快取裡已有的 onnx
/// （量化版優先），快取沒有才用通用預設檔。
fn target_onnx(config: &RuntimeConfig, cache_dir: &Path) -> String {
    if let Some(file) = config
        .embed_model_file
        .as_deref()
        .map(str::trim)
        .filter(|file| !file.is_empty())
    {
        return file.replace('\\', "/");
    }
    let cached = memory_embed_fetch::cached_onnx_files(cache_dir);
    cached
        .iter()
        .find(|rel| memory_embed_fetch::is_quantized(rel))
        .or_else(|| cached.first())
        .cloned()
        .unwrap_or_else(|| String::from(memory_embed_fetch::DEFAULT_ONNX))
}

const BACKFILL_BATCH: usize = 64;

/// 啟動 embedding 背景緒：補齊缺少的模型檔、載入模型、暖機，再回填缺 embedding 的既有列。
/// 模型下載或載入失敗時記事件後結束，語意檢索停用。
pub fn spawn_embed_worker(state: Arc<AppState>) {
    thread::spawn(move || {
        if !state.config.embed_enabled {
            return;
        }
        let Some(db) = state.memory_db.as_ref() else {
            return;
        };
        let cache_dir = resolve_cache_dir(&state.config);
        let _ = std::fs::create_dir_all(&cache_dir);

        let mut onnx = target_onnx(&state.config, &cache_dir);
        if !memory_embed_fetch::is_complete(&cache_dir, &onnx) {
            state.record_system_event(format!(
                "embed-download: e5-small 模型檔 {onnx} 不在本地，開始自行下載（連線 10s／讀取 30s／單檔 600s 逾時）"
            ));
            let state_ev = state.clone();
            match memory_embed_fetch::download_missing(&cache_dir, &onnx, move |msg| {
                state_ev.record_system_event(msg);
            }) {
                Ok(()) => {
                    state.record_system_event(format!("embed-download: {onnx} 下載完成"));
                }
                Err(e) => {
                    if let Some(cached) = memory_embed_fetch::cached_onnx_files(&cache_dir)
                        .into_iter()
                        .next()
                    {
                        state.record_system_event(format!(
                            "embed-download: {onnx} 下載失敗（{e}），改用既有快取 {cached} 載入（半成品留待下次續傳）"
                        ));
                        onnx = cached;
                    } else {
                        state.record_system_event(format!(
                            "embed-download: 失敗（{e}），語意檢索本輪停用（退回 trigram），已保留半成品待下次續傳"
                        ));
                        return;
                    }
                }
            }
        }

        if !init(&cache_dir, &onnx) {
            state.record_system_event("embed: e5-small 本地載入失敗，語意檢索停用（退回 trigram）");
            return;
        }
        let _ = embed_passage("暖機 warmup");
        state.record_system_event(format!("embed: e5-small 模型就緒（{EMBED_DIM} 維）"));

        let sqlite = &db.sqlite;
        let mut total = 0usize;
        loop {
            let batch = match sqlite.rows_missing_embedding(BACKFILL_BATCH) {
                Ok(rows) => rows,
                Err(_) => break,
            };
            if batch.is_empty() {
                break;
            }
            for (id, text, tags) in &batch {
                let joined = if tags.is_empty() {
                    text.clone()
                } else {
                    format!("{} {}", text, tags.join(" "))
                };
                crate::panic_guard::guard_iteration(&state, "embed_backfill", || {
                    if let Some(v) = embed_passage(&joined) {
                        let _ = sqlite.set_embedding(id, &vec_to_blob(&v));
                    }
                });
            }
            total += batch.len();
            thread::sleep(Duration::from_millis(50));
        }
        state.record_system_event(format!("embed-backfill: {total} embedded"));
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn target_onnx_prefers_setting_then_cached_quantized_then_default() {
        let dir = std::env::temp_dir().join(format!("clitalk-embed-target-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let write = |rel: &str| {
            let p = memory_embed_fetch::snapshot_dir(&dir).join(rel);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(&p, b"content").unwrap();
        };
        let mut config = RuntimeConfig::default();
        assert_eq!(target_onnx(&config, &dir), memory_embed_fetch::DEFAULT_ONNX);

        for rel in memory_embed_fetch::SUPPORT_FILES {
            write(rel);
        }
        write("onnx/model_a.onnx");
        assert_eq!(target_onnx(&config, &dir), "onnx/model_a.onnx");

        write("onnx/model_b_qint8.onnx");
        assert_eq!(target_onnx(&config, &dir), "onnx/model_b_qint8.onnx");

        config.embed_model_file = Some(String::from("onnx\\model_custom.onnx"));
        assert_eq!(target_onnx(&config, &dir), "onnx/model_custom.onnx");

        config.embed_model_file = Some(String::from("  "));
        assert_eq!(target_onnx(&config, &dir), "onnx/model_b_qint8.onnx");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn cosine_identical_is_one() {
        let v = vec![0.1, 0.2, 0.3, 0.4];
        let c = cosine(&v, &v);
        assert!(
            (c - 1.0).abs() < 1e-6,
            "cosine of identical should be 1, got {c}"
        );
    }

    #[test]
    fn cosine_orthogonal_is_zero() {
        let a = vec![1.0, 0.0, 0.0];
        let b = vec![0.0, 1.0, 0.0];
        assert!(cosine(&a, &b).abs() < 1e-6);
    }

    #[test]
    fn cosine_handles_zero_vector() {
        let a = vec![0.0, 0.0, 0.0];
        let b = vec![1.0, 2.0, 3.0];
        let c = cosine(&a, &b);
        assert_eq!(c, 0.0);
        assert!(!c.is_nan());
        assert_eq!(cosine(&[1.0, 2.0], &[1.0]), 0.0);
    }

    #[test]
    fn blob_roundtrip_le_bytes() {
        let v = vec![0.0f32, 1.5, -2.25, 3.125, 384.0];
        let blob = vec_to_blob(&v);
        assert_eq!(blob.len(), v.len() * 4);
        assert_eq!(&blob[0..4], &0.0f32.to_le_bytes());
        assert_eq!(&blob[4..8], &1.5f32.to_le_bytes());
        let back = blob_to_vec(&blob).expect("roundtrip");
        assert_eq!(back, v);
        assert!(blob_to_vec(&[1, 2, 3]).is_none());
    }

    #[test]
    #[ignore]
    fn embed_real_model_returns_384_dims() {
        let dir = std::env::var("CLITALK_EMBED_TEST_DIR")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|_| std::env::temp_dir().join("clitalk-embed-test-models"));
        let onnx = memory_embed_fetch::DEFAULT_ONNX;
        memory_embed_fetch::download_missing(&dir, onnx, |m| println!("{m}")).expect("download");
        assert!(init(&dir, onnx), "model should load");
        let v = embed_query("測試").expect("embed");
        assert_eq!(v.len(), EMBED_DIM);
    }

    #[test]
    #[ignore]
    fn embed_zh_related_pairs_rank_above_unrelated() {
        let dir = std::env::temp_dir().join("clitalk-embed-test-models");
        let onnx = memory_embed_fetch::DEFAULT_ONNX;
        memory_embed_fetch::download_missing(&dir, onnx, |m| println!("{m}")).expect("download");
        assert!(init(&dir, onnx), "model should load");
        let q = embed_query("看牙醫").expect("q");
        let related = embed_passage("牙齒痛").expect("p1");
        let unrelated = embed_passage("台中花園開發").expect("p2");
        let c_rel = cosine(&q, &related);
        let c_unrel = cosine(&q, &unrelated);
        println!("[calibration] 看牙醫↔牙齒痛 cosine = {c_rel:.4}");
        println!("[calibration] 看牙醫↔台中花園 cosine = {c_unrel:.4}");
        assert!(
            c_rel > c_unrel,
            "related pair ({c_rel:.4}) should rank above unrelated ({c_unrel:.4})"
        );
    }
}
