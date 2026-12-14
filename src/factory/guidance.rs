use std::io;
use std::path::Path;

use super::model::GuidanceEntry;
use super::store;
use crate::state::AppState;

pub const GUIDANCE_SKILL_NAME: &str = "factory-guidance";

pub const GUIDANCE_KIND: &str = crate::skill_defaults::REFERENCE_ONLY_SKILL_KIND;

const GUIDANCE_DESCRIPTION: &str = "工具工廠方法指引（只供程式讀取、不注入任何 agent）：任務審查每次寫任務卡前重新讀這份；改這裡就改下一次的方法";

pub const GUIDANCE_CONTENT: &str = "# 工具工廠方法指引

這份指引是方法。每件任務都依它的目標與實際資料現場判斷，任務卡現場寫。

## 提取參數
1. 把任務拆成做法與參數。參數是從任務中提取的可變動項目：值改變時，達成任務的過程維持相同。
2. 過程會隨它改變的項目屬於做法，寫進程式。
3. 每個參數寫清楚型別、是否必填、預設值與說明。使用者常省略的條件設成選填，預設值取最常見的用法。
4. 另外寫一組合法、與這次不同的參數值（exampleParams），代表同一類任務的另一個案例。

## 選定與驗證資料來源
1. 以使用者實際會看到的頁面為準：依使用者所在地區選用對應的地區站與語系，數值的幣別與單位和頁面一致。
2. 找出該頁面使用的資料來源，用同一組條件取得數值，和頁面顯示的數值比對；兩者一致才採用這個來源。
3. 先前做法提供的來源同樣經過這個比對；不一致時改用與頁面一致的來源，並記錄差異。
4. 回應明確標示幣別與單位的來源優先採用。
5. 驗收的對照值取自使用者看到的頁面，寫明出處。
6. 找不到可比對的頁面時，把「數值未經獨立驗證」寫進 limits，輸出也註明。

## 判斷可行性
1. 把目標逐項列出。
2. 每一項依實際抓到的資料判斷：在沙箱裡以公開 HTTPS 取得需要的欄位，這一項就可行；其餘項目寫明理由，判為不可行。
3. 可行的項目全部實作；不可行的項目告知使用者。

## 寫驗收目標
1. 驗收目標的數量和任務的複雜度相當。
2. 每條寫目標、怎麼驗、通過條件，只看試跑的退出碼、stdout、stderr 與 state 就能判定。
3. 涵蓋任務真正在意的面向，包含數值和使用者看到的頁面一致，以及換一組參數後的結果。

## 寫輸出規則
1. 從任務本身讀出使用者要什麼結果、什麼時候要。
2. 把這個選擇寫進 outputExample 與 acceptance；輸出行為中符合參數定義的項目做成參數。
3. outputExample 用實際看到的欄位寫，內容是人看得懂的〈回覆語言〉。";

pub const GUIDANCE_ENTRY_PREFIX: &str = crate::skill_defaults::FACTORY_GUIDANCE_ENTRY_PREFIX;

pub const OUTBOUND_PRIVACY_ENTRY_NAME: &str = "factory-guidance-outbound-privacy";

pub const OUTBOUND_PRIVACY_DESCRIPTION: &str = "工具透過網路連線外部網站或服務時適用：調查訪客識別值、宣告對外隱私等級，建置與安全審查照宣告的等級進行";

pub const OUTBOUND_PRIVACY_GUIDANCE: &str = "### 方法條目：對外隱私
每支工具對外都是全新的無痕訪客，如同新開的無痕視窗：網站看到的每一次執行都是第一次來的訪客。

#### 隱私等級（規則由系統固定）
- 等級 0（無痕，預設）：同一次執行內，工具自由收送來源要求的 cookie、session、token，並在執行時完成來源要求的握手與驗證；這些值留在記憶體，執行結束全部丟棄。state 只存任務結果。
- 等級 1（輪換身分）：來源要求跨次同一位訪客時使用。工具只經外殼的 `rotatingIdentity(name, maxAgeDays, create)` 保存一個身分值；這個值由工具隨機產生或由來源網站核發，內容與使用者無關。超過 maxAgeDays 天，外殼呼叫 create() 換新。
- 需要登入或個人帳號才拿得到的項目：feasibility 標 `feasible: false`，由系統告知使用者；其餘項目照常建置。

#### 任務審查：調查與決定等級
1. 調查瀏覽一律用全新的無痕瀏覽器 context：每一次造訪都開全新無痕瀏覽器 context，不指定持久化的使用者資料目錄，造訪結束就關閉瀏覽器。
2. 找出訪客識別值：用兩個各自全新的無痕 context 各造訪一次資料來源，記下兩次收到與送出的 cookie 值、請求網址與內容裡的 ID 和 token，逐項比對。兩次之間值不同的是訪客識別值，完整寫進 `privacy.observedIdentifiers`；兩次相同的值是公開常數，程式本體可以直接使用。
3. 依調查結果選能完成任務的最低等級，寫進 `privacy.level`，依據寫進 `privacy.reason`；等級 1 另寫 `identityName`（英數、底線、連字號，40 字內）與 `maxAgeDays`（1–30 的整數）。
4. 把選定的等級與理由寫成 `program.limits` 的一行，以「隱私等級」開頭；系統依 `privacy` 統一成標準寫法。

#### 建置：照宣告的等級實作
1. 請求只帶 params 的任務條件與執行時向來源取得的值；使用者的個人資料留在使用者端。
2. 訪客識別值每次執行時向來源重新取得、存在變數裡使用；程式本體的文字（含註解與字串）只寫取得它們的做法。`privacy.observedIdentifiers` 由系統逐一比對。
3. 等級 0：cookie、session、token 與握手都在同一次執行內取得並留在記憶體。
4. 等級 1：跨次身分只經 `await rotatingIdentity(identityName, maxAgeDays, create)` 取得，名稱與天數用任務卡宣告的值；其餘 cookie、session、token 照等級 0 處理。
5. 對外請求一律用 fetch（外殼經由 fetch 記錄本次執行的 cookie）；state 一律經 stateWrite 寫入。

#### 安全審查：對照宣告的等級
實作與任務卡 `privacy` 宣告的等級完全一致，且符合上面「建置」的每一點；任何一點不一致即退件。

#### 系統每次執行都強制執行
- stateWrite 拒寫本次執行收送過的 cookie 值；rotatingIdentity 只在等級 1、名稱與天數等於任務卡宣告時可用；保留檔名 `__identity_` 只給 rotatingIdentity 使用。
- 試跑前比對程式本體與 `privacy.observedIdentifiers`；試跑後逐檔掃描 state。";

/// 讀指引：有可用的共用記錄就讀它的內容；記錄不存在 → 寫入種子並回種子內容。
/// 記錄被隔離、是個人技能或內容是空的 → 回種子內容。
pub fn read_guidance(state: &AppState) -> String {
    let builtin = || crate::site_settings::localize(GUIDANCE_CONTENT);
    match state.registry.find_imported_skill(GUIDANCE_SKILL_NAME) {
        Some(skill) => {
            if skill.quarantined || skill.owner_agent_id.is_some() {
                return builtin();
            }
            let body = crate::agent_workspace::skill_body(&skill);
            if body.trim().is_empty() {
                builtin()
            } else {
                body
            }
        }
        None => {
            state.registry.add_imported_skill_if_missing(
                String::from(GUIDANCE_SKILL_NAME),
                String::from(GUIDANCE_DESCRIPTION),
                String::from(GUIDANCE_KIND),
                String::from(GUIDANCE_CONTENT),
            );
            builtin()
        }
    }
}

/// 追加條目寫成檔名時用的字元：英數、連字號、底線、句點保留，其餘換成底線。
fn entry_file_stem(name: &str) -> String {
    name.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

/// 讀追加方法條目：先補對外隱私的種子（記錄存在就不覆寫），再列出名稱以 [`GUIDANCE_ENTRY_PREFIX`]
/// 開頭、共用、未隔離、內容非空的記錄，依名稱排序。回傳的條目還沒有 `path`。
pub fn read_guidance_entries(state: &AppState) -> Vec<GuidanceEntry> {
    state.registry.add_imported_skill_if_missing(
        String::from(OUTBOUND_PRIVACY_ENTRY_NAME),
        String::from(OUTBOUND_PRIVACY_DESCRIPTION),
        String::from(GUIDANCE_KIND),
        String::from(OUTBOUND_PRIVACY_GUIDANCE),
    );
    let mut entries: Vec<GuidanceEntry> = state
        .registry
        .list_imported_skills()
        .into_iter()
        .filter(|skill| {
            skill.name.len() > GUIDANCE_ENTRY_PREFIX.len()
                && skill.name.starts_with(GUIDANCE_ENTRY_PREFIX)
                && skill.enabled
                && !skill.quarantined
                && skill.owner_agent_id.is_none()
        })
        .filter_map(|skill| {
            let content = crate::agent_workspace::skill_body(&skill);
            if content.trim().is_empty() {
                return None;
            }
            Some(GuidanceEntry {
                description: skill
                    .description
                    .split_whitespace()
                    .collect::<Vec<_>>()
                    .join(" "),
                name: skill.name,
                content,
                path: String::new(),
            })
        })
        .collect();
    entries.sort_by(|a, b| a.name.cmp(&b.name));
    entries
}

/// 任務審查開跑前把追加條目落到 `jobs/<id>/guidance/`：先清掉上一次的檔案，每個條目寫一個 `.md`
/// （任務審查讀全文用，`path` 填絕對路徑），再把整份索引寫成 `index.json`。`index.json` 是這次任務審查的
/// 索引快照：任務卡驗證與引用快照都以它為準。
pub fn materialize_entries(
    data_dir: &Path,
    job_id: &str,
    entries: Vec<GuidanceEntry>,
) -> io::Result<Vec<GuidanceEntry>> {
    let dir = store::job_guidance_dir(data_dir, job_id);
    match std::fs::remove_dir_all(&dir) {
        Ok(()) => {}
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(err) => return Err(err),
    }
    std::fs::create_dir_all(&dir)?;
    let mut taken: Vec<String> = Vec::new();
    let mut written = Vec::with_capacity(entries.len());
    for mut entry in entries {
        let stem = entry_file_stem(&entry.name);
        let mut file = format!("{stem}.md");
        let mut n = 2;
        while taken.contains(&file) {
            file = format!("{stem}-{n}.md");
            n += 1;
        }
        taken.push(file.clone());
        let path = std::path::absolute(dir.join(&file))?;
        store::write_text(&path, &entry.content)?;
        entry.path = path.to_string_lossy().to_string();
        written.push(entry);
    }
    store::write_json(&index_path(data_dir, job_id), &written)?;
    Ok(written)
}

fn index_path(data_dir: &Path, job_id: &str) -> std::path::PathBuf {
    store::job_guidance_dir(data_dir, job_id).join("index.json")
}

/// 讀回任務審查時的索引快照；沒有快照 → 空。
pub fn load_entries_snapshot(data_dir: &Path, job_id: &str) -> Vec<GuidanceEntry> {
    std::fs::read_to_string(index_path(data_dir, job_id))
        .ok()
        .and_then(|raw| serde_json::from_str(&raw).ok())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::RuntimeConfig;

    #[test]
    fn guidance_is_seeded_once_reference_only_and_read_fresh() {
        let state = AppState::new(RuntimeConfig {
            data_dir: None,
            ..RuntimeConfig::default()
        });
        assert!(
            state
                .registry
                .find_imported_skill(GUIDANCE_SKILL_NAME)
                .is_none()
        );
        let localized = crate::site_settings::localize(GUIDANCE_CONTENT);
        assert!(!localized.contains(crate::site_settings::REPLY_LANGUAGE_TOKEN));
        let first = read_guidance(&state);
        assert_eq!(first, localized);
        let seeded = state
            .registry
            .find_imported_skill(GUIDANCE_SKILL_NAME)
            .expect("seeded");
        assert_eq!(seeded.kind, "guidance");
        assert!(crate::skill_defaults::is_reference_only_skill(&seeded));

        state.registry.add_imported_skill_if_missing(
            String::from(GUIDANCE_SKILL_NAME),
            String::from("x"),
            String::from("guidance"),
            String::from("不會寫入"),
        );
        assert_eq!(read_guidance(&state), localized);

        state.registry.upsert_imported_skill(
            String::from(GUIDANCE_SKILL_NAME),
            String::from("x"),
            String::from("guidance"),
            String::from("EDITED_GUIDANCE"),
            None,
            crate::model::SkillOrigin::User,
        );
        assert_eq!(read_guidance(&state), "EDITED_GUIDANCE");
        assert_eq!(read_guidance(&state), "EDITED_GUIDANCE");
    }

    #[test]
    fn guidance_content_is_method_only() {
        for needle in [
            "提取參數",
            "選定與驗證資料來源",
            "使用者實際會看到的頁面",
            "判斷可行性",
            "寫驗收目標",
            "寫輸出規則",
            "exampleParams",
        ] {
            assert!(GUIDANCE_CONTENT.contains(needle), "缺「{needle}」");
        }
        for banned in ["NO_CHANGE", "silent()", "範本：", "沒有變化時應該安靜"] {
            assert!(!GUIDANCE_CONTENT.contains(banned), "不該有「{banned}」");
        }
        assert!(!GUIDANCE_CONTENT.contains("隱私"));
    }

    fn state() -> AppState {
        AppState::new(RuntimeConfig {
            data_dir: None,
            ..RuntimeConfig::default()
        })
    }

    fn names(entries: &[GuidanceEntry]) -> Vec<&str> {
        entries.iter().map(|entry| entry.name.as_str()).collect()
    }

    #[test]
    fn guidance_entries_seed_privacy_once_and_pick_up_new_shared_records() {
        let state = state();
        let entries = read_guidance_entries(&state);
        assert_eq!(names(&entries), vec![OUTBOUND_PRIVACY_ENTRY_NAME]);
        assert_eq!(entries[0].description, OUTBOUND_PRIVACY_DESCRIPTION);
        assert_eq!(entries[0].content, OUTBOUND_PRIVACY_GUIDANCE);
        let seeded = state
            .registry
            .find_imported_skill(OUTBOUND_PRIVACY_ENTRY_NAME)
            .expect("seeded");
        assert_eq!(seeded.kind, "guidance");
        assert!(crate::skill_defaults::is_reference_only_skill(&seeded));

        state.registry.upsert_imported_skill(
            String::from(OUTBOUND_PRIVACY_ENTRY_NAME),
            String::from("改過的適用時機"),
            String::from("guidance"),
            String::from("EDITED_PRIVACY"),
            None,
            crate::model::SkillOrigin::User,
        );
        let entries = read_guidance_entries(&state);
        assert_eq!(entries[0].content, "EDITED_PRIVACY");
        assert_eq!(entries[0].description, "改過的適用時機");

        state.registry.upsert_imported_skill(
            String::from("factory-guidance-x"),
            String::from("工具處理 X 時適用\n  第二行"),
            String::from("prompt"),
            String::from("X_METHOD"),
            None,
            crate::model::SkillOrigin::User,
        );
        read_guidance(&state);
        let entries = read_guidance_entries(&state);
        assert_eq!(
            names(&entries),
            vec!["factory-guidance-outbound-privacy", "factory-guidance-x"]
        );
        assert_eq!(entries[1].description, "工具處理 X 時適用 第二行");
        assert_eq!(entries[1].content, "X_METHOD");

        let mut all = state.registry.list_imported_skills();
        for skill in [
            crate::model::ImportedSkill {
                name: String::from("factory-guidance-quarantined"),
                content: String::from("Q"),
                quarantined: true,
                ..Default::default()
            },
            crate::model::ImportedSkill {
                name: String::from("factory-guidance-personal"),
                content: String::from("P"),
                owner_agent_id: Some(String::from("discord_user_1")),
                ..Default::default()
            },
            crate::model::ImportedSkill {
                name: String::from("factory-guidance-empty"),
                content: String::from("   "),
                ..Default::default()
            },
            crate::model::ImportedSkill {
                name: String::from(GUIDANCE_ENTRY_PREFIX),
                content: String::from("bare"),
                ..Default::default()
            },
        ] {
            all.push(skill);
        }
        state.registry.replace_imported_skills(all);
        assert_eq!(
            names(&read_guidance_entries(&state)),
            vec!["factory-guidance-outbound-privacy", "factory-guidance-x"]
        );

        state
            .registry
            .set_skill_enabled("factory-guidance-x", false);
        assert_eq!(
            names(&read_guidance_entries(&state)),
            vec!["factory-guidance-outbound-privacy"]
        );
        state.registry.set_skill_enabled("factory-guidance-x", true);
        assert_eq!(
            names(&read_guidance_entries(&state)),
            vec!["factory-guidance-outbound-privacy", "factory-guidance-x"]
        );
    }

    #[test]
    fn materialized_entries_are_absolute_files_and_the_index_snapshot() {
        let dir = crate::factory::testkit::temp_dir("guidance-files");
        let id = "f2-1-0";
        let entry = |name: &str, content: &str| GuidanceEntry {
            name: name.to_string(),
            description: format!("{name} 的適用時機"),
            content: content.to_string(),
            path: String::new(),
        };
        let written = materialize_entries(
            &dir,
            id,
            vec![
                entry("factory-guidance-a", "A_TEXT"),
                entry("factory-guidance-b/c", "BC_TEXT"),
            ],
        )
        .expect("materialize");
        assert_eq!(written.len(), 2);
        for item in &written {
            let path = std::path::Path::new(&item.path);
            assert!(path.is_absolute(), "{}", item.path);
            assert!(path.starts_with(store::job_guidance_dir(&dir, id)));
            assert_eq!(std::fs::read_to_string(path).expect("read"), item.content);
        }
        assert!(written[1].path.ends_with("factory-guidance-b_c.md"));
        assert_eq!(load_entries_snapshot(&dir, id), written);

        let again =
            materialize_entries(&dir, id, vec![entry("factory-guidance-a", "A2")]).expect("again");
        assert!(!std::path::Path::new(&written[1].path).exists());
        assert_eq!(load_entries_snapshot(&dir, id), again);
        assert!(load_entries_snapshot(&dir, "f2-9-9").is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn outbound_privacy_guidance_is_a_self_contained_method_entry() {
        for needle in [
            "方法條目：對外隱私",
            "等級 0（無痕，預設）",
            "等級 1（輪換身分）",
            "rotatingIdentity(name, maxAgeDays, create)",
            "`feasible: false`",
            "每一次造訪都開全新無痕瀏覽器 context",
            "不指定持久化的使用者資料目錄",
            "兩個各自全新的無痕 context",
            "兩次之間值不同的是訪客識別值",
            "privacy.observedIdentifiers",
            "兩次相同的值是公開常數",
            "最低等級",
            "以「隱私等級」開頭",
            "請求只帶 params 的任務條件",
            "對外請求一律用 fetch",
            "完全一致",
        ] {
            assert!(
                OUTBOUND_PRIVACY_GUIDANCE.contains(needle),
                "對外隱私條目缺「{needle}」"
            );
        }
        for banned in ["例如", "像是", "比如"] {
            assert!(
                !OUTBOUND_PRIVACY_GUIDANCE.contains(banned),
                "不該有「{banned}」"
            );
        }
    }
}
