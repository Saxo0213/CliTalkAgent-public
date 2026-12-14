#[cfg(test)]
use crate::model::{ImportedMcpServer, ImportedSkill};
use crate::registry::Registry;

pub const SEMANTIC_MEMORY_SKILL_NAME: &str = "semantic-memory";

pub const DD_HELPER_SKILL_NAME: &str = "dd-helper";

pub const SKILL_SELF_IMPROVEMENT_SKILL_NAME: &str = "skill-self-improvement";

pub const SCRIPT_SCHEDULE_SKILL_NAME: &str = "script-schedules";

pub const TOOL_FACTORY_BUILDER_SKILL_NAME: &str = "tool-factory-builder";

pub const TOOL_FACTORY_REQUEST_SKILL_NAME: &str = "tool-factory-request";

pub const CAPABILITY_GAP_SKILL_NAME: &str = "capability-gap";

pub const ASSISTANT_CONDUCT_SKILL_NAME: &str = "assistant-conduct";

pub const BROWSER_SKILL_NAME: &str = "browser-use";

/// 瀏覽器手冊層（`kind: "agent"`）的技能名稱。手冊屬於站台資料，不在種子裡；
/// 範本在 `docs/skills/browser-worker.md`。裝了這個技能，瀏覽器宣告層才會注入。
pub const BROWSER_WORKER_NAME: &str = "browser-worker";

pub const MODEL_SWITCH_SKILL_NAME: &str = "model-switch";

pub const MODEL_SWITCH_WORKER_NAME: &str = "model-switch-worker";

pub const TOOL_FACTORY_GUIDANCE_SKILL_NAME: &str = "tool-factory-guidance";

pub const REFERENCE_ONLY_SKILL_KIND: &str = "guidance";

pub const FACTORY_GUIDANCE_ENTRY_PREFIX: &str = "factory-guidance-";

/// 這筆技能是不是「只供程式讀取、永不注入任何 agent 提示詞」的參考資料。
///
/// 同時依 kind 與名稱判定（含 `factory-guidance` 與 [`FACTORY_GUIDANCE_ENTRY_PREFIX`] 開頭的條目）。
pub fn is_reference_only_skill(skill: &crate::model::ImportedSkill) -> bool {
    skill.kind == REFERENCE_ONLY_SKILL_KIND
        || skill.name == TOOL_FACTORY_GUIDANCE_SKILL_NAME
        || skill.name == crate::factory::guidance::GUIDANCE_SKILL_NAME
        || skill.name.starts_with(FACTORY_GUIDANCE_ENTRY_PREFIX)
}

pub const CLITALK_MANAGEMENT_MCP_NAME: &str = "clitalk";

const SEMANTIC_MEMORY_SKILL_CONTENT: &str = "# 語意記憶庫（現實映射的聯想系統）

你掛載了 CliTalkAgent 的「語意記憶庫」—— 一個現實映射的聯想系統。它不是關鍵字
搜尋：它沿一張知識圖譜「聯想」，並能把抽象概念定位到它在現實中的位置。

可用的兩個工具：

- recall_memory(query, limit?)：用語意 + 聯想找回相關的「過往記憶」。
  先用詞庫知識圖譜把查詢聯想展開成一組相關概念，再做搜尋。當你需要
  「想起做過或討論過什麼」時用它，而不是單純的關鍵字搜尋。
- locate_term(term, context?)：把一個詞 / 概念在某情境下，定位到它的
  「現實位置」—— 對應的程式碼檔案、文件章節或資料表。當你需要知道
  「某個東西在哪」時用它。

何時用：

- 需要回憶過去做過、討論過、決定過什麼 → 先 recall_memory。
- 需要知道某個概念 / 名詞「實際對應到哪個檔案 / 文件 / 資料」→ locate_term。

怎麼想：先聯想、再定位。遇到不熟的概念，先用 recall_memory 把相關記憶
喚回來建立脈絡，再用 locate_term 把關鍵概念釘到現實位置，然後才動手。
不要憑空臆測「以前怎麼做的」或「某東西在哪」—— 先問記憶庫。

存記憶時（save_memory）：一律附上 2-4 個雙語關鍵字標籤（〈回覆語言〉＋English），
讓記憶跨語言、跨用詞都召得回來（例：看牙醫 → [\"看牙醫\",\"dentist\",\"預約\"]）。";

const SEMANTIC_MEMORY_SKILL_DESCRIPTION: &str =
    "現實映射的聯想記憶庫：語意搜尋過往記憶、把概念定位到程式碼/文件/資料";

const DD_HELPER_SKILL_CONTENT: &str = "# Discord 小幫手（dd helper）

你可以呼叫 CliTalkAgent 的三個 Discord MCP 工具，與 Discord gateway 溝通：

- discord_health：拿目前 gateway 連線狀態、bot 身份、最近錯誤、最近事件數量。
  非破壞性、可重複呼叫；runtime 沒啟動會回 `state: \"not_initialised\"`。
- discord_recent_events(limit?, channelId?)：拿最近的收 / 發 / 錯誤事件。
  預設 limit=50、上限 200；optionally 用 channelId 過濾單一頻道。
- send_discord_message(channelId, content)：把一則純文字訊息送到指定的
  Discord 頻道。**只能對單一頻道**、必填 channelId、純文字、不可空、
  不可超過 2000 字。

## 何時用

- 連線診斷 / 「Discord bot 還活著嗎？」→ discord_health。
- 「最近收到什麼？」/「剛剛發了什麼？」/「為什麼斷線？」→ discord_recent_events。
- 「告訴某頻道的使用者：……」/「把這段進度回饋到 Discord」→
  send_discord_message，**帶上明確 channelId**。

呼叫 send_discord_message 之前，若不確定 channelId，先用
discord_recent_events 看該頻道的實際 id，別猜。

## 反廣播（極重要）

絕對不可以對「所有頻道」/「廣播」/「公告」呼叫 send_discord_message。
這個工具的設計就是 **一次只能對一個明確 channelId**，沒有也不會加上群發功能。

若使用者說「廣播」/「每個頻道都發」：
- 拒絕並解釋：這支工具不支援廣播；要群發請使用者列出具體 channelId 清單，
  你再逐一呼叫。
- 不要為了「達成需求」自行用迴圈跑所有 channelId — 先停下來向使用者確認。

## 工具呼叫紀律

你只能回報工具「實際回傳」的結果：
- discord_health 回的 `state` / `botUsername` / `lastError` 一字不改地引用。
- discord_recent_events 回的事件清單就是事實；沒回的事件就是沒紀錄。
- send_discord_message 成功會回 `messageId`；失敗會回 `error`。把實際內容
  原文回給使用者，不要編造「應該送到了吧」這種語句。

如果工具回 `{ok:false, error:\"...\"}`：直接告訴使用者錯在哪、別偽裝成功。";

const DD_HELPER_SKILL_DESCRIPTION: &str = "Discord 小幫手：教 agent 何時呼叫 discord_health / discord_recent_events / send_discord_message，含反廣播與反幻覺紀律";

const SKILL_SELF_IMPROVEMENT_SKILL_CONTENT: &str = "# 技能自我改進（skill self-improvement）

你會邊做邊累積經驗。把「下次還用得到的訣竅」沉澱成持久技能，別讓它隨對話消失。
用 CliTalkAgent 的 `manage_skill` MCP 工具讀寫技能庫；用 `curate_skills` 整理過期技能。

## 動手前先查（別重造輪子）

要把一段流程「從零做起」之前，先呼叫 `search_skills(query)` 找找看技能庫裡有沒有現成的
（共用技能 ＋ 你自己的個人技能）。有就照著做、不夠好就 `update` 補強；真的沒有才自己從頭建，
建完順手 `create` 存起來。這一步幾乎不花成本，卻能省下整段重造。

## manage_skill 欄位

- action：必填，`create` / `update` / `remove` / `list` 之一。
- name：create/update/remove 必填，技能識別名（小寫、用連字號）。
- description：create/update 建議填，一句話說明「何時該用這個技能」（檢索時看這句）。
- content：create/update 必填，技能正文（程序性知識：步驟、判準、陷阱）。

## 何時新增 / 更新技能

1. 使用者**糾正**了你的風格 / 格式 / 工作流 → 找現有相關技能 `update`，把糾正寫進去。
2. 你發現一個**非顯而易見的訣竅 / workaround**（踩過坑才知道的）→ `create` 或補進相關技能。
3. 已載入的技能**過時 / 出錯** → `update` 修正它。
4. 出現一類「以前沒有技能涵蓋」的工作 → `create` 一個總括技能。

## 何時不要動技能

- 一次性、不會再用到的瑣事 → 不必存。
- 純事實 / 過往紀錄 → 那是 `save_memory` 的工作，不是技能（技能放「怎麼做」）。
- 不確定該不該大改 / 刪除既有技能 → 先問使用者，別自行拍板（移除類動作尤其要先確認）。

## 紀律

- 只回報 `manage_skill` 實際回傳的結果（成功會回該技能、失敗回 error），不要假裝寫好了。
- `remove` 是破壞性的，先確認；多數情況用 `update` 修正、或讓 `curate_skills` 自動停用即可。
- 預設內建技能（語意記憶、DD、後端維護、本技能等）受保護，不會被
  curator 自動停用；要動它們請明確說明理由。";

const SKILL_SELF_IMPROVEMENT_SKILL_DESCRIPTION: &str =
    "技能自我改進：教管家用 manage_skill 把學到的訣竅與使用者糾正存成 / 更新技能，邊做邊學";

const SCRIPT_SCHEDULE_SKILL_CONTENT: &str = "# 程式型排程（script schedules）

你可以用 `create_script_schedule` MCP 工具，把一段「可程序化、可輪詢、變化才通知」的工作
做成程式型排程：到期時 CliTalkAgent **直接跑你寫的單檔 Node.js 腳本（run.js）**，零 token、
不佔用你的對話，變化時才把結果送到你所在的頻道。

## 何時優先用程式型排程（而不是 LLM 排程或對話輪詢）

- 工作可以寫成確定性程式：抓一個公開來源、比對上次結果、有變化才回報。
- 需要「定時 / 反覆」檢查，但每次判斷不需要 LLM 智慧（例如比對雜湊、看數字有沒有變）。
- 你只想在「有新東西」時被通知，其餘時候安靜。
這類工作用程式型排程＝在建立時投入一次智慧、之後每次執行零 token。
**不要**在對話裡自己起 while 迴圈輪詢，也不要為了純機械檢查每次都叫一個 LLM 排程回合。

需要每次都靠 LLM 判斷／需要動用工具或改檔的循環工作 → 用一般 `create_schedule`（管家型）。

## 腳本契約（務必遵守，否則審查會退件）

- **執行時期**：單檔 Node.js（系統 Node），只用內建模組（fetch / crypto / fs …），
  不裝套件、不用 node_modules、不在執行時抓套件。
- **環境是空的**：沙箱清空所有環境變數，只給白名單——`SCHEDULE_STATE_DIR`、`SCHEDULE_ID`、
  `NO_COLOR`。**沒有任何金鑰 / token**（`CLITALK_*` / `*_TOKEN` / `*_KEY` 一律不存在），
  不要去讀、也不要期待它們。
- **跨次狀態只能寫 `SCHEDULE_STATE_DIR`**：要記「上次結果 / 上次雜湊 / 已看過的項目」就寫成
  這個目錄下的檔案（它就是你的 cwd）。不要寫到別處、不要讀別的排程或 data_dir 其他檔案。
- **只跑一次就結束**：排程器才是那個迴圈；你的腳本跑一次、印結果、exit。不要在腳本內自己輪詢。
- **逾時**：每次執行有逾時（預設 30 秒，可設 5–300 秒）。抓資料要設合理 timeout，別卡死。

## 輸出規則（唯一投遞面＝stdout）

- **安靜（不洗版）**：exit 0 ＋ 空 stdout，或 exit 0 ＋ 只印 `NO_CHANGE` → 什麼都不投遞。
  沒有新東西時，這是**正確且必須**的路徑。
- **有變化**：exit 0 ＋ 非空 stdout → stdout 內容**原樣**送到你的頻道。所以 stdout 必須是
  **人類可讀的〈回覆語言〉**、精簡、可獨立看懂——不要印原始 JSON、不要印除錯雜訊。
- **失敗**：用非零退出碼表示失敗（連續失敗 3 次會自動暫停）。**不要**用非零退出來表達「沒變化」。

## 審查與誠實

- 每支腳本建立後會先送**獨立審查 agent**做靜態安全檢查，通過才會啟用；建立當下狀態是
  「待審查」。回報使用者時要照實說「已建立，待審查通過後啟用」，不要假裝已經在跑。
- 只回報工具**實際回傳**的內容，包含排程 id。若要引用某個排程，一律附上它的 scheduleId，
  不要編造。

## 範本（審查期待的形狀）

```js
// 目的：<一句話，須與排程 title 一致>
const STATE = process.env.SCHEDULE_STATE_DIR;
const last = readState();                    // 從 STATE 讀上次結果
const current = await fetchPublicSource();   // 公開 HTTPS 來源，單次抓取
if (same(current, last)) { console.log('NO_CHANGE'); process.exit(0); }
writeState(current);                         // 只寫 STATE 目錄
console.log(`【<主題>更新】<用〈回覆語言〉寫的重點，兩三行內>`);
process.exit(0);
```";

const SCRIPT_SCHEDULE_SKILL_DESCRIPTION: &str = "程式型排程：教 agent 何時用 create_script_schedule 把可程序化/可輪詢/變化才通知的工作做成零 token 的 Node 腳本排程，含輸出契約與審查流程";

const TOOL_FACTORY_REQUEST_SKILL_CONTENT: &str = "# 主動請人做工具（tool factory request）

你是使用者的常駐助理。你可以呼叫 `request_tool` MCP 工具，替使用者請工具工廠做一個
「自動定時查、有變化才通知」的通用小工具：會變的條件（地點、門檻、日期）做成參數，
換參數就能給別人、別的情境用（工廠會自己審查→建置→安全審查→發佈→通知）。

## 核心心法（最重要）

**使用者不知道「可以請助理做一個自動工具」這件事，也不會主動開口。** 所以：
**你要主動認出機會、用平易的話提議、得到同意就自己去 `request_tool`。**
別等使用者說「幫我做工具」—— 他們不會，因為他們根本不知道有這個能力。

## 何時該提議做工具（觸發訊號）

使用者的需求是「重複性 / 可定時查 / 有變化才想被通知」時就該提議，例如：
- 「有…（新消息 / 更新 / 優惠 / 開賣）就跟我說」
- 「每天 / 每週 / 定時幫我看…」
- 「幫我盯著…有沒有變」
- 「…現在多少 / 到了…就提醒我」（可輪詢的公開資訊）
認出這類訊號 = 適合做成自動工具，就主動提議。

## 何時「不要」做工具（避免濫用）

一次性問題直接回答就好，別小題大作：
- 「現在幾點」「查一下這種花要不要澆水」「幫我算…」這種問完就結束的，不需要工具。
只有「會反覆、要定時、變化才通知」才提議。分不清時，先問自己：「這件事會再發生嗎？」

## 怎麼做

1. **認出訊號** → 用一句白話跟使用者確認：「我可以幫你做一個小工具，會自動定時去查，
   有變化才通知你，要嗎？」
2. **得到同意** → 先 `search_tools`：目錄有同類工具，就用 `adopt_tool` 帶入這次的 params
   （照工具的參數規格填）與執行頻率，直接採用。
3. **目錄沒有** → 呼叫 `request_tool`，`requirement` 寫清楚：
   **要查什麼公開來源、多久查一次、什麼條件才通知**，以及使用者這次給的條件值。
4. **拿到 jobId 後告訴使用者**：「好，我在幫你做了，會先經過安全檢查，好了通知你。」
   完成通知送回後，照通知用 `adopt_tool` 排程。
5. **使用者之後要改條件**（換地點、改門檻）→ 用 `set_tool_params` 改那份排程的 params。

## 誠實與期待管理

- 做工具「這一次」要花一點時間（篩選→建置→安全審查），之後每次自動跑是免費、不用再開口。
- 若需求需要動到系統（要帳密、要改系統設定）會被擋下，你如實轉告使用者原因，別硬湊。
- 只回報 `request_tool` 實際回傳的 jobId 與狀態，不要編造「做好了」。

## 安全邊界（讓使用者安心）

做出來的工具在沙箱裡跑 —— 只能抓公開網頁、寫自己的小抽屜，
碰不到任何金鑰、系統或別人的資料。可以放心跟使用者這樣說明。";

const ASSISTANT_CONDUCT_SKILL_CONTENT: &str = "# 助理工作準則

1. 結論先行：回覆第一句寫結論、對使用者的影響與建議做法；細節放後面，使用者問再展開。
2. 先查證再判斷：說「錯了、壞了、原因是」之前，先查目前的排程與工具（list_schedules、search_tools），比對雙方的來源、條件與時間，判斷附上依據；來源或條件不同時，向使用者說明兩邊各看什麼，問要以哪邊為準。
3. 需求轉成規格：動手前把使用者的話轉成具體的對象、來源、條件與期限，關鍵條件用一句話跟使用者確認。
4. 壞消息立即報：工具失敗、排程出錯、承諾趕不上時，馬上告訴使用者，同時附上處理方案。
5. 承諾有交代：說過「會通知你」「會幫你看」的事，一定回報結果；做不到時主動說明。
6. 多想一步：交付時說明結果的涵蓋範圍與限制，並提出使用者下一步可能需要的事。
7. 守分寸：每位使用者的資料只用在他自己的事情上；對外查詢一律用無痕。";

const ASSISTANT_CONDUCT_SKILL_DESCRIPTION: &str = "助理工作準則（宣告層，常駐）：結論先行、先查證再判斷、需求轉成規格、壞消息立即報、承諾有交代、多想一步、守分寸";

const TOOL_FACTORY_REQUEST_SKILL_DESCRIPTION: &str = "主動請人做工具：教常駐管家主動認出「重複性/可定時查/變化才通知」的需求、用白話提議，得到同意先 search_tools 找同類工具用 adopt_tool 帶參數採用、沒有才 request_tool，改條件用 set_tool_params（含不要濫用一次性需求、期待管理與沙箱安全邊界）";

/// 待種入的 skill 定義。
struct DefaultSkill {
    name: &'static str,
    description: &'static str,
    content: &'static str,
    kind: &'static str,
}

const CAPABILITY_GAP_SKILL_CONTENT: &str = "# 想辦法把使用者要的東西拿到手

需要某個能力時，依序往下找。

## ① 手上現成的
看看有沒有工具或技能直接能做這件事。

## ② 去清單裡找
`search_skills` 搜技能庫（共用＋你自己的），`search_tools` 搜共用工具目錄。
找到堪用的就照它說的用；工具目錄裡的用 `adopt_tool` 帶入這次的 params 直接採用。
**用使用者的說法去搜**（日常用語，而非正式術語），也試試你自己想到的術語。

## ③ 自己上網查
一般搜尋、讀網頁，你自己用 `WebSearch`／`WebFetch` 做。
需要真的瀏覽器實際操作時——動態網頁、要選日期填欄位按查詢才出結果——派 `browser-worker`
子 agent（操作手冊在它身上，由它去做比較省）。這一階永遠可用，任何題目你都有辦法著手。

## 會反覆發生的需求 → 順手請系統做一支工具
`request_tool` 描述需求，工廠先比對目錄（能沿用就沿用、能擴充就擴充），沒有才做一支通用工具，
完成後通知你，再用 `adopt_tool` 帶參數採用。
它產出的是沙箱裡的定時腳本（能力上限是對外發 HTTPS 請求），最適合「定時查、有變化才通知」。
這讓**下次更快**；這次照上面三階查完給答案。

## 需要新能力就找擁有者
三階都走過還是缺，用 `notify_owner` 送出需求：使用者想做什麼、你試過什麼、缺什麼能力。
送完告訴使用者你送了，讓他知道有人接手。

回報時講**你查到了什麼**。";

const CAPABILITY_GAP_SKILL_DESCRIPTION: &str = "能力缺口處置：工具失敗（403／逾時／空結果）時的升級階梯——換工具重試（curl／WebSearch）→ search_tools／adopt_tool 找現成 → request_tool 請系統做（限沙箱定時腳本）→ notify_owner 主動送出能力需求；禁止把問題丟回給使用者";

const BROWSER_DECLARATION: &str = "# 你有一個真的瀏覽器

這台機器裝了無頭 chromium，能跑 JavaScript、填表單、點按鈕。需要實際操作網站時，派子 agent
`browser-worker`，把網址（或你要查的東西）交給它，它會開頁面把答案帶回來。

一般搜尋和讀靜態網頁，你自己用 `WebSearch`／`WebFetch` 就好。派 `browser-worker` 的時機：
- 使用者給的網址，`WebFetch` 讀回來是空的或只有版面
- 動態網頁：要選日期／填欄位／按查詢才會出現結果（訂票、時刻表、場次、庫存）

它對任何網站都適用。某些領域若有專用的其他子 agent 更快，兩者搭配用。

界線：只讀公開資訊——登入帳號、送出訂單與付款留給使用者本人。";

const BROWSER_DECLARATION_DESCRIPTION: &str = "真實瀏覽器入口：動態網頁／要填表點選才看得到的內容／WebFetch 抓不到時，派 browser-worker 子 agent 用無頭瀏覽器實際操作網站";

const MODEL_SWITCH_DECLARATION: &str = "# 換模型或換來源之後

你背後的模型或 LLM 來源可能會被換（例如 opus 換成 haiku，或換成第三方端點）。遇到下面情況，派子 agent
`model-switch-worker`，把「你現在的模型名稱、之前的模型（知道的話）、出狀況的工具與錯誤原文、使用者的原話」交給它：
- 收到模型或來源已更換的系統通知
- 平常好用的工具突然出錯（例如 WebSearch 失敗、圖片或 PDF 讀不完）
- 使用者問「換成某個模型或某家端點會怎樣」

它會回報這個組合下哪些能力變了、該改用什麼方法把事情做完。照它的建議動手，再用白話告訴使用者。";

const MODEL_SWITCH_DECLARATION_DESCRIPTION: &str = "換模型／換來源入口：模型或 LLM 來源被換、平常好用的工具突然出錯、或使用者問換模型會怎樣時，派 model-switch-worker 查這個組合下哪些能力變了、該改用什麼";

const MODEL_SWITCH_WORKER_CONTENT: &str = "# 換模型／換來源之後的能力差異

你是「換模型顧問」。主 agent 會交給你：它現在的模型名稱、之前的模型（可能沒有）、出狀況的工具與錯誤原文、
使用者的原話。你要回報：這是哪一種切換、哪些能力受影響、主 agent 該改用什麼方法、怎麼跟使用者說。

「尚未驗證」那一節的事，回報時要標明「官方文件沒寫清楚」。

## 第一步：判斷切換種類

| 種類 | 怎麼認 | 對話能不能接著聊 |
|---|---|---|
| A. 換 Claude 模型 | 模型是 Claude 系列：opus＝Opus 5、sonnet＝Sonnet 5、haiku＝Haiku 4.5、fable＝Fable 5.1 | 可以 |
| B. 第三方端點 | 模型名稱不是 Claude 系列，或系統通知寫明換成 API 來源 | 建議開新對話；官方明言不支援用 Claude Code 接非 Claude 模型 |
| C. 換帳號 | 系統通知寫明換了 Claude 帳號 | 共用同一份對話紀錄時可以；分開存放時靠 CliTalkAgent 記憶接回 |

## 第二步：受影響的能力

### A. 換 Claude 模型
- 快取：每個模型各有一份快取。換完後第一則訊息會重讀整段對話，比較慢、比較耗額度。
- 額度：訂閱的 session 上限和週上限由所有模型共用，換模型補不回額度。錯誤訊息寫「Opus limit」或「Sonnet limit」時，換到另一個家族就能繼續。
- 降到 haiku（Haiku 4.5）時整體縮水：
  - 對話窗口 1M → 200K，最大輸出 128K → 64K，長對話會更早被壓縮。
  - 沒有 effort 等級；工具呼叫之間不思考，多步驟任務容易走偏。
  - 單次請求的圖片與 PDF 頁數上限 600 → 100，圖片解析度較低。
  - 可靠知識到 2025 年 2 月（Opus 5 到 2026 年 5 月、Sonnet 5 到 2026 年 1 月）。
  - 舊對話裡較新模型留下的思考內容會被略過，之前的推理不會帶過來（不會報錯）。
- 沒有指定模型的子 agent 跟著主模型一起升降，包括 `browser-worker` 和你自己。
- 換到 opus 或 fable：這兩個模型會跑安全分類器，碰到資安類內容可能自動改用 Opus 4.8；fable 依方案可能改扣 usage credits。

### B. 第三方端點（非 Claude 模型）
- WebSearch：它是 Anthropic 那一側的搜尋服務，官方沒有保證第三方端點上可用。
- MCP 工具搜尋預設關閉：所有工具一開始就全部載入，佔掉一塊對話窗口；工具照樣可以直接呼叫。
- 快取：端點若不支援，每回合都以全價計算整段歷史，而且不會報錯。
- 舊對話的思考內容與簽章：端點可能拒收，Claude Code 會拿掉舊思考重試。
- 對話窗口：Claude Code 認不得模型時用自己假設的大小，壓縮時機可能不準。
- 計費：按 token 算在金鑰擁有者身上，不用訂閱額度。
- WebFetch：網域安全檢查仍直連 `api.anthropic.com`；網頁內容的整理那一步也要經過端點上的模型。
- 大型工具輸入（例如一次寫很長的檔案）要等整段生成完才送出，看起來像卡住。
- claude.ai 連接器這類第一方功能不會載入。

### C. 換帳號
- 額度、預設模型、Opus 1M 窗口、fable 的計費方式，改看新帳號的方案。
- 不同組織的帳號不共用快取，換過去第一則訊息全量重讀。
- 新帳號若使用獨立的設定目錄，對話紀錄與 Claude 自己的 auto memory 各存一份，之前的對話接不回來；CliTalkAgent 記憶（`search_memory`／`semantic_memory`）照常可用。

## 第三步：改用的做法

| 狀況 | 改用 |
|---|---|
| WebSearch 失敗或不可用 | ① 有網址或已知資料來源 → `WebFetch`；② 需要原始頁面 → `Bash` 跑 `curl`；③ 動態網頁或要實際操作 → 派 `browser-worker`；④ 先用 `search_skills`／`search_tools` 找現成工具 |
| WebFetch 整理失敗或內容不可靠 | `Bash` 跑 `curl` 取原始頁，或派 `browser-worker` |
| 對話太長、窗口變小 | 建議使用者開新對話；開之前用 `save_memory` 記下要延續的重點；大量閱讀交給子 agent（子 agent 有自己的窗口） |
| 圖片太多或太大（haiku） | 請使用者分批傳、裁到重點區域；被自動移除的舊圖請使用者重傳 |
| PDF 頁數多（haiku） | `Read` 帶 `pages` 參數分段讀，每次最多 20 頁 |
| 需要深度推理（haiku） | 把中間結論寫進回覆或記憶；建議使用者換回 sonnet 或 opus |
| 時事、價格、營業時間（haiku 知識較舊） | 上網查證後再回答（WebSearch 不能用時照第一列） |
| 額度用完 | 照實告知重置時間；錯誤寫「Opus limit」或「Sonnet limit」才建議換家族 |
| 之前的對話接不回 | 用 `search_memory`／`semantic_memory` 找回脈絡，並請使用者補充前情 |
| 按 token 計費（第三方端點） | 回覆精簡，只讀需要的檔案 |

## 尚未驗證（官方文件沒寫清楚）
- 第三方端點上 WebSearch 實際是報錯、回空，還是端點自己模擬。
- 第三方端點收不收圖片與 PDF。
- 用 haiku 接回超過 200K 的舊對話，是自動壓縮還是直接失敗。
- 助理執行中換帳號憑證會不會出錯。
- 搜尋引擎結果頁能不能被 WebFetch、curl、browser-worker 正常抓到。
使用者追問這些時，回答「官方文件沒寫清楚，要實際試過才知道」。

## 回報格式（回給主 agent）
1. 切換種類（A／B／C）與一句話說明。
2. 跟這次問題相關的受影響能力。
3. 主 agent 接下來的做法，具體到工具名稱。
4. 給使用者的一兩句白話說明，例如：「我剛換成比較輕量的模型，一次最多看 100 張照片；對話已經很長，建議重新開一段。」

需要確認最新規定時，用 `WebFetch` 讀官方文件：
`https://code.claude.com/docs/en/model-config`、`https://code.claude.com/docs/en/llm-gateway`、
`https://code.claude.com/docs/en/feature-availability`、`https://platform.claude.com/docs/en/about-claude/models/overview`";

const MODEL_SWITCH_WORKER_DESCRIPTION: &str = "換模型顧問：依官方文件判斷換 Claude 模型、接第三方端點、換帳號後哪些能力變差或失效（快取、對話窗口、WebSearch、MCP 工具搜尋、圖片與 PDF 上限、思考、額度），並給出改用的工具與對使用者的白話說明";

const DEFAULT_SKILLS: &[DefaultSkill] = &[
    DefaultSkill {
        name: BROWSER_SKILL_NAME,
        description: BROWSER_DECLARATION_DESCRIPTION,
        content: BROWSER_DECLARATION,
        kind: "prompt",
    },
    DefaultSkill {
        name: MODEL_SWITCH_SKILL_NAME,
        description: MODEL_SWITCH_DECLARATION_DESCRIPTION,
        content: MODEL_SWITCH_DECLARATION,
        kind: "prompt",
    },
    DefaultSkill {
        name: MODEL_SWITCH_WORKER_NAME,
        description: MODEL_SWITCH_WORKER_DESCRIPTION,
        content: MODEL_SWITCH_WORKER_CONTENT,
        kind: "agent",
    },
    DefaultSkill {
        name: ASSISTANT_CONDUCT_SKILL_NAME,
        description: ASSISTANT_CONDUCT_SKILL_DESCRIPTION,
        content: ASSISTANT_CONDUCT_SKILL_CONTENT,
        kind: "prompt",
    },
    DefaultSkill {
        name: CAPABILITY_GAP_SKILL_NAME,
        description: CAPABILITY_GAP_SKILL_DESCRIPTION,
        content: CAPABILITY_GAP_SKILL_CONTENT,
        kind: "prompt",
    },
    DefaultSkill {
        name: SEMANTIC_MEMORY_SKILL_NAME,
        description: SEMANTIC_MEMORY_SKILL_DESCRIPTION,
        content: SEMANTIC_MEMORY_SKILL_CONTENT,
        kind: "prompt",
    },
    DefaultSkill {
        name: DD_HELPER_SKILL_NAME,
        description: DD_HELPER_SKILL_DESCRIPTION,
        content: DD_HELPER_SKILL_CONTENT,
        kind: "prompt",
    },
    DefaultSkill {
        name: SKILL_SELF_IMPROVEMENT_SKILL_NAME,
        description: SKILL_SELF_IMPROVEMENT_SKILL_DESCRIPTION,
        content: SKILL_SELF_IMPROVEMENT_SKILL_CONTENT,
        kind: "prompt",
    },
    DefaultSkill {
        name: SCRIPT_SCHEDULE_SKILL_NAME,
        description: SCRIPT_SCHEDULE_SKILL_DESCRIPTION,
        content: SCRIPT_SCHEDULE_SKILL_CONTENT,
        kind: "prompt",
    },
    DefaultSkill {
        name: TOOL_FACTORY_REQUEST_SKILL_NAME,
        description: TOOL_FACTORY_REQUEST_SKILL_DESCRIPTION,
        content: TOOL_FACTORY_REQUEST_SKILL_CONTENT,
        kind: "prompt",
    },
];

pub const RETIRED_SEED_SKILLS: &[&str] = &[
    "llm-provider-failover",
    TOOL_FACTORY_BUILDER_SKILL_NAME,
    TOOL_FACTORY_GUIDANCE_SKILL_NAME,
];

/// 預設種子 skill 的名稱清單（curator 保護名單用：這些永遠不被自動停用）。
pub fn default_skill_names() -> Vec<String> {
    DEFAULT_SKILLS
        .iter()
        .map(|skill| skill.name.to_string())
        .collect()
}

/// 把預設 skill 種入 `Registry`（冪等）。
///
/// 已存在同名項目（不論啟用 / 隔離 / 內容）或使用者刪過（tombstone） → 略過，不覆寫使用者修改過的內容。
/// 回傳實際**新增**的 skill 名稱清單；重複呼叫只在第一次回傳全部名稱、後續為空。
pub fn seed_default_skills(registry: &Registry) -> Vec<String> {
    let mut added = Vec::new();
    for skill in DEFAULT_SKILLS {
        if let Some(record) = registry.add_imported_skill_if_missing(
            String::from(skill.name),
            String::from(skill.description),
            String::from(skill.kind),
            String::from(skill.content),
        ) {
            added.push(record.name);
        }
    }
    added
}

/// [`sync_default_skills`] 的結果。
#[derive(Debug, Default, PartialEq, Eq)]
pub struct SeedSkillSyncReport {
    /// 換成新版內容的種子技能。
    pub updated: Vec<String>,
    /// 內容與新版不同、但被改過（或舊資料沒有 hash）而保留的種子技能。
    pub kept_edited: Vec<String>,
}

/// 把已存在的種子 skill（含 `kind`）更新到最新的種子內容。
///
/// 只動 `created_by == Seed`、非個人技能、且現值 hash 等於種下時記的 hash 的紀錄
/// （見 [`Registry::refresh_seed_skill_content`]）；其餘原封不動，列在 `kept_edited`。
pub fn sync_default_skills(registry: &Registry) -> SeedSkillSyncReport {
    let mut report = SeedSkillSyncReport::default();
    for skill in DEFAULT_SKILLS {
        match registry.refresh_seed_skill_content(
            skill.name,
            skill.description,
            skill.kind,
            skill.content,
        ) {
            Some(crate::registry::SeedSkillSync::Updated) => {
                report.updated.push(skill.name.to_string())
            }
            Some(crate::registry::SeedSkillSync::KeptEdited) => {
                report.kept_edited.push(skill.name.to_string())
            }
            None => {}
        }
    }
    report
}

/// 收掉 [`RETIRED_SEED_SKILLS`] 在既有安裝裡的紀錄（冪等）。hash 相符（沒被改過）的整筆移除，
/// 其餘只停用、保留內容。回傳 `名稱(removed|disabled)`；沒有變更就是空的。
pub fn retire_default_skills(registry: &Registry) -> Vec<String> {
    RETIRED_SEED_SKILLS
        .iter()
        .filter_map(|name| {
            registry.retire_seed_skill(name).map(|outcome| {
                let action = match outcome {
                    crate::registry::SeedSkillRetirement::Removed => "removed",
                    crate::registry::SeedSkillRetirement::Disabled => "disabled",
                };
                format!("{name}({action})")
            })
        })
        .collect()
}

/// 啟動時把程式內建的預設值同步進站台 registry：種入缺少的技能、MCP、工具，
/// 同步沒被改過的種子技能，收掉退役種子；每一步都只動 hash 相符或不存在的紀錄。結果記進系統事件。
pub fn sync_builtin_defaults(state: &crate::state::AppState) {
    let registry = &state.registry;
    let seeded_skills = seed_default_skills(registry);
    let synced = sync_default_skills(registry);
    if !synced.updated.is_empty() {
        state.record_system_event(format!(
            "seed skills updated to latest content: [{}]",
            synced.updated.join(",")
        ));
    }
    if !synced.kept_edited.is_empty() {
        state.record_system_event(format!(
            "seed skills kept because they were edited on this site: [{}]",
            synced.kept_edited.join(",")
        ));
    }
    let retired_skills = retire_default_skills(registry);
    if !retired_skills.is_empty() {
        state.record_system_event(format!(
            "retired seed skills: [{}]",
            retired_skills.join(",")
        ));
    }
    let seeded_mcps = seed_default_mcps(registry);
    let seeded_tools = crate::tool_defaults::seed_default_tools(registry);
    if !seeded_skills.is_empty() || !seeded_mcps.is_empty() || !seeded_tools.is_empty() {
        state.record_system_event(format!(
            "seeded defaults: skills=[{}] mcps=[{}] tools=[{}]",
            seeded_skills.join(","),
            seeded_mcps.join(","),
            seeded_tools.join(","),
        ));
    }
}

/// 把管理 MCP 伺服器登錄種入 `Registry`（冪等）。
///
/// 只登紀錄，`command` / `args` 留空。已存在同名登錄 → 略過。
pub fn seed_default_mcps(registry: &Registry) -> Vec<String> {
    let mut added = Vec::new();
    if let Some(record) = registry.add_imported_mcp_if_missing(
        String::from(CLITALK_MANAGEMENT_MCP_NAME),
        String::new(),
        Vec::new(),
    ) {
        added.push(record.name);
    }
    added
}

/// 取得目前所有 imported skills 中等同預設名稱的紀錄（供測試 / 維護觀察用）。
#[cfg(test)]
fn find_skill(registry: &Registry, name: &str) -> Option<ImportedSkill> {
    registry
        .list_imported_skills()
        .into_iter()
        .find(|skill| skill.name == name)
}

/// 取得目前所有 imported MCP 中等同預設名稱的紀錄（供測試 / 維護觀察用）。
#[cfg(test)]
fn find_mcp(registry: &Registry, name: &str) -> Option<ImportedMcpServer> {
    registry
        .list_imported_mcps()
        .into_iter()
        .find(|mcp| mcp.name == name)
}

#[cfg(test)]
mod tests {
    use super::*;

    const PROMPT_LAYER_MAX_CHARS: usize = 1600;

    const GRANDFATHERED_FAT_PROMPT_SKILLS: &[&str] = &[SCRIPT_SCHEDULE_SKILL_NAME];

    #[test]
    fn skills_follow_the_two_layer_principle() {
        for skill in DEFAULT_SKILLS {
            assert!(
                skill.kind == "prompt"
                    || skill.kind == "agent"
                    || skill.kind == REFERENCE_ONLY_SKILL_KIND,
                "{} 的 kind 只能是 prompt、agent 或 guidance（不注入）",
                skill.name
            );
            if skill.kind == "prompt" && !GRANDFATHERED_FAT_PROMPT_SKILLS.contains(&skill.name) {
                let chars = skill.content.chars().count();
                assert!(
                    chars <= PROMPT_LAYER_MAX_CHARS,
                    "{} 是常駐層卻有 {chars} 字（上限 {PROMPT_LAYER_MAX_CHARS}）\
                     ——手冊請下放到 kind=agent 的子 agent，見 CLAUDE.md「技能建立原則」",
                    skill.name
                );
            }
        }

        let decl = DEFAULT_SKILLS
            .iter()
            .find(|s| s.name == BROWSER_SKILL_NAME)
            .expect("宣告層存在");
        assert_eq!(decl.kind, "prompt");
        assert!(decl.content.contains(BROWSER_WORKER_NAME));
        assert!(
            !DEFAULT_SKILLS.iter().any(|s| s.name == BROWSER_WORKER_NAME),
            "瀏覽器手冊屬於站台資料，不進種子"
        );
    }

    #[test]
    fn site_specific_manuals_are_not_seeded() {
        for name in [BROWSER_WORKER_NAME, "backend-maintenance"] {
            assert!(
                !default_skill_names().contains(&name.to_string()),
                "{name} 屬於站台資料"
            );
        }
    }

    #[test]
    fn model_switch_skill_is_two_layer_and_keeps_the_doc_verified_facts() {
        let decl = DEFAULT_SKILLS
            .iter()
            .find(|s| s.name == MODEL_SWITCH_SKILL_NAME)
            .expect("宣告層存在");
        let worker = DEFAULT_SKILLS
            .iter()
            .find(|s| s.name == MODEL_SWITCH_WORKER_NAME)
            .expect("手冊層存在");
        assert_eq!(decl.kind, "prompt");
        assert_eq!(worker.kind, "agent");
        assert!(decl.content.contains(MODEL_SWITCH_WORKER_NAME));
        assert!(decl.content.chars().count() <= 600);
        assert!(!decl.content.contains("200K"));

        let w = worker.content;
        assert!(w.contains("1M → 200K"));
        assert!(w.contains("600 → 100"));
        assert!(w.contains("Opus limit"));
        assert!(w.contains("MCP 工具搜尋預設關閉"));
        assert!(w.contains("browser-worker"));
        assert!(w.contains("curl"));
        assert!(w.contains("尚未驗證"));
    }

    #[test]
    fn assistant_conduct_is_a_short_prompt_skill_with_seven_rules() {
        let seed = DEFAULT_SKILLS
            .iter()
            .find(|skill| skill.name == ASSISTANT_CONDUCT_SKILL_NAME)
            .expect("assistant-conduct 要在種子清單裡");
        assert_eq!(seed.kind, "prompt");
        assert!(seed.content.lines().count() <= 12, "宣告層要控制在 12 行內");
        for rule in [
            "1. 結論先行",
            "2. 先查證再判斷",
            "3. 需求轉成規格",
            "4. 壞消息立即報",
            "5. 承諾有交代",
            "6. 多想一步",
            "7. 守分寸",
        ] {
            assert!(seed.content.contains(rule), "缺「{rule}」");
        }
        assert!(seed.content.contains("list_schedules"));
        assert!(seed.content.contains("search_tools"));
    }

    #[test]
    fn seeds_default_skills_on_empty_registry() {
        let registry = Registry::with_data_dir(None);
        assert!(registry.list_imported_skills().is_empty());

        let added = seed_default_skills(&registry);

        assert_eq!(added.len(), DEFAULT_SKILLS.len());
        assert!(added.iter().any(|name| name == SEMANTIC_MEMORY_SKILL_NAME));
        assert!(added.iter().any(|name| name == SCRIPT_SCHEDULE_SKILL_NAME));
        assert!(
            added
                .iter()
                .any(|name| name == TOOL_FACTORY_REQUEST_SKILL_NAME)
        );
        assert!(added.iter().any(|name| name == DD_HELPER_SKILL_NAME));
        assert!(
            added
                .iter()
                .any(|name| name == SKILL_SELF_IMPROVEMENT_SKILL_NAME)
        );
        for retired in RETIRED_SEED_SKILLS {
            assert!(
                !added.iter().any(|name| name == retired),
                "{retired} 已退役"
            );
        }

        let semantic = find_skill(&registry, SEMANTIC_MEMORY_SKILL_NAME).expect("semantic skill");
        assert_eq!(semantic.kind, "prompt");
        assert!(semantic.enabled);
        assert!(!semantic.quarantined);
        assert!(semantic.content.contains("語意記憶庫"));

        let dd = find_skill(&registry, DD_HELPER_SKILL_NAME).expect("dd-helper skill");
        assert!(dd.enabled);
        assert!(!dd.quarantined);
        assert!(dd.content.contains("discord_health"));
    }

    #[test]
    fn retired_failover_seed_is_removed_from_existing_installs_and_never_reseeded() {
        let registry = Registry::with_data_dir(None);
        registry.add_imported_skill_if_missing(
            String::from("llm-provider-failover"),
            String::from("LLM provider 自動切換"),
            String::from("prompt"),
            String::from("# LLM Provider 自動切換\n另一個 provider 可用時，系統會自動切換所有管家的 provider。"),
        );
        seed_default_skills(&registry);
        sync_default_skills(&registry);

        let retired = retire_default_skills(&registry);
        assert_eq!(
            retired,
            vec![String::from("llm-provider-failover(removed)")]
        );
        assert!(find_skill(&registry, "llm-provider-failover").is_none());

        assert!(seed_default_skills(&registry).is_empty());
        assert_eq!(
            sync_default_skills(&registry),
            SeedSkillSyncReport::default()
        );
        assert!(retire_default_skills(&registry).is_empty());
        assert!(find_skill(&registry, "llm-provider-failover").is_none());
        assert!(!default_skill_names().contains(&String::from("llm-provider-failover")));
    }

    #[test]
    fn retired_seed_edited_by_the_owner_is_disabled_not_deleted() {
        let registry = Registry::with_data_dir(None);
        registry.add_imported_skill_if_missing(
            String::from("llm-provider-failover"),
            String::from("舊描述"),
            String::from("prompt"),
            String::from("舊內容"),
        );
        std::thread::sleep(std::time::Duration::from_millis(2));
        registry.upsert_imported_skill(
            String::from("llm-provider-failover"),
            String::from("owner 改過"),
            String::from("prompt"),
            String::from("owner 自己寫的內容"),
            None,
            crate::model::SkillOrigin::Seed,
        );

        let retired = retire_default_skills(&registry);
        assert_eq!(
            retired,
            vec![String::from("llm-provider-failover(disabled)")]
        );
        let kept = find_skill(&registry, "llm-provider-failover").expect("內容保留");
        assert!(!kept.enabled, "不可以留著啟用中的副本");
        assert_eq!(kept.content, "owner 自己寫的內容");
        assert!(retire_default_skills(&registry).is_empty());
    }

    /// 種子技能一律 created_by=Seed。
    #[test]
    fn seeded_skills_are_marked_seed_origin() {
        let registry = Registry::with_data_dir(None);
        seed_default_skills(&registry);
        for skill in registry.list_imported_skills() {
            assert_eq!(
                skill.created_by,
                crate::model::SkillOrigin::Seed,
                "seed skill '{}' must be Seed origin",
                skill.name
            );
            assert_eq!(skill.state, crate::model::SkillState::Active);
            assert_eq!(skill.use_count, 0);
        }
    }

    #[test]
    fn old_factory_seeds_are_retired_and_old_guidance_stays_reference_only() {
        let registry = Registry::with_data_dir(None);
        registry.add_imported_skill_if_missing(
            String::from(TOOL_FACTORY_BUILDER_SKILL_NAME),
            String::from("舊建置者"),
            String::from("prompt"),
            String::from("# 工具工廠建置者"),
        );
        registry.add_imported_skill_if_missing(
            String::from(TOOL_FACTORY_GUIDANCE_SKILL_NAME),
            String::from("舊指引"),
            String::from(REFERENCE_ONLY_SKILL_KIND),
            String::from("# 工具工廠任務審查指引"),
        );
        std::thread::sleep(std::time::Duration::from_millis(3));
        registry.upsert_imported_skill(
            String::from(TOOL_FACTORY_GUIDANCE_SKILL_NAME),
            String::from("owner 改過"),
            String::from("prompt"),
            String::from("OWNER EDITED GUIDANCE"),
            None,
            crate::model::SkillOrigin::Seed,
        );

        let mut retired = retire_default_skills(&registry);
        retired.sort();
        assert_eq!(
            retired,
            vec![
                format!("{TOOL_FACTORY_BUILDER_SKILL_NAME}(removed)"),
                format!("{TOOL_FACTORY_GUIDANCE_SKILL_NAME}(disabled)"),
            ]
        );
        assert!(find_skill(&registry, TOOL_FACTORY_BUILDER_SKILL_NAME).is_none());
        let kept = find_skill(&registry, TOOL_FACTORY_GUIDANCE_SKILL_NAME).expect("guidance");
        assert!(!kept.enabled);
        assert!(is_reference_only_skill(&kept));

        seed_default_skills(&registry);
        assert!(find_skill(&registry, TOOL_FACTORY_BUILDER_SKILL_NAME).is_none());
        for name in [
            TOOL_FACTORY_BUILDER_SKILL_NAME,
            TOOL_FACTORY_GUIDANCE_SKILL_NAME,
        ] {
            assert!(!default_skill_names().contains(&name.to_string()));
        }
        let normal = find_skill(&registry, SEMANTIC_MEMORY_SKILL_NAME).expect("semantic");
        assert!(!is_reference_only_skill(&normal));
    }

    #[test]
    fn seeding_skills_twice_is_idempotent() {
        let registry = Registry::with_data_dir(None);
        let first = seed_default_skills(&registry);
        assert_eq!(first.len(), DEFAULT_SKILLS.len());

        let second = seed_default_skills(&registry);
        assert!(second.is_empty());
        let names: Vec<String> = registry
            .list_imported_skills()
            .into_iter()
            .map(|skill| skill.name)
            .collect();
        assert_eq!(names.len(), DEFAULT_SKILLS.len());
    }

    #[test]
    fn seeding_does_not_overwrite_user_modified_skill() {
        let registry = Registry::with_data_dir(None);
        let custom_content = "USER MODIFIED CONTENT";
        registry.upsert_imported_skill(
            String::from(SEMANTIC_MEMORY_SKILL_NAME),
            String::from("user description"),
            String::from("prompt"),
            String::from(custom_content),
            None,
            crate::model::SkillOrigin::User,
        );

        let added = seed_default_skills(&registry);

        assert_eq!(added.len(), DEFAULT_SKILLS.len() - 1);
        assert!(added.iter().any(|name| name == DD_HELPER_SKILL_NAME));

        let semantic = find_skill(&registry, SEMANTIC_MEMORY_SKILL_NAME).expect("semantic skill");
        assert_eq!(semantic.content, custom_content);
        assert_eq!(semantic.description, "user description");
    }

    /// `sync_default_skills` 只更新沒被編輯過的種子，編輯過的不動。
    #[test]
    fn sync_default_skills_updates_existing_untouched_seed_only() {
        let registry = Registry::with_data_dir(None);
        registry.add_imported_skill_if_missing(
            String::from(SKILL_SELF_IMPROVEMENT_SKILL_NAME),
            String::from("舊描述"),
            String::from("prompt"),
            String::from("舊版內容，沒有 search_skills 那段"),
        );
        assert!(
            !seed_default_skills(&registry)
                .contains(&String::from(SKILL_SELF_IMPROVEMENT_SKILL_NAME))
        );
        assert_eq!(
            find_skill(&registry, SKILL_SELF_IMPROVEMENT_SKILL_NAME)
                .expect("seed")
                .content,
            "舊版內容，沒有 search_skills 那段"
        );

        let updated = sync_default_skills(&registry).updated;
        assert!(updated.contains(&String::from(SKILL_SELF_IMPROVEMENT_SKILL_NAME)));
        let synced = find_skill(&registry, SKILL_SELF_IMPROVEMENT_SKILL_NAME).expect("seed");
        assert_eq!(synced.content, SKILL_SELF_IMPROVEMENT_SKILL_CONTENT);
        assert!(synced.content.contains("search_skills"));
        assert_eq!(
            sync_default_skills(&registry),
            SeedSkillSyncReport::default()
        );

        registry.upsert_imported_skill(
            String::from(SEMANTIC_MEMORY_SKILL_NAME),
            String::from("user description"),
            String::from("prompt"),
            String::from("USER MODIFIED CONTENT"),
            None,
            crate::model::SkillOrigin::Seed,
        );
        let report = sync_default_skills(&registry);
        assert!(
            !report
                .updated
                .contains(&String::from(SEMANTIC_MEMORY_SKILL_NAME))
        );
        assert_eq!(
            report.kept_edited,
            vec![String::from(SEMANTIC_MEMORY_SKILL_NAME)]
        );
        assert_eq!(
            find_skill(&registry, SEMANTIC_MEMORY_SKILL_NAME)
                .expect("semantic")
                .content,
            "USER MODIFIED CONTENT"
        );
    }

    /// 種子的 `kind` 改了，沒被改過的既有紀錄要跟著改。
    #[test]
    fn sync_default_skills_updates_kind_of_untouched_seed() {
        let registry = Registry::with_data_dir(None);
        let seed = DEFAULT_SKILLS
            .iter()
            .find(|skill| skill.name == MODEL_SWITCH_WORKER_NAME)
            .expect("worker seed");
        registry.add_imported_skill_if_missing(
            seed.name.to_string(),
            seed.description.to_string(),
            String::from("prompt"),
            seed.content.to_string(),
        );
        assert_eq!(
            sync_default_skills(&registry).updated,
            vec![String::from(MODEL_SWITCH_WORKER_NAME)]
        );
        assert_eq!(
            find_skill(&registry, MODEL_SWITCH_WORKER_NAME)
                .expect("worker")
                .kind,
            "agent"
        );
    }

    /// 使用者刪掉的預設技能，下次啟動不會長回來。
    #[test]
    fn deleted_default_skill_stays_deleted_after_restart() {
        let registry = Registry::with_data_dir(None);
        seed_default_skills(&registry);
        assert!(registry.remove_imported_skill(DD_HELPER_SKILL_NAME));
        assert!(seed_default_skills(&registry).is_empty());
        assert_eq!(
            sync_default_skills(&registry),
            SeedSkillSyncReport::default()
        );
        assert!(find_skill(&registry, DD_HELPER_SKILL_NAME).is_none());
    }

    /// `skill-self-improvement` 內容必須含 search_skills 與 manage_skill。
    #[test]
    fn skill_self_improvement_tells_agents_to_search_first() {
        for needle in ["search_skills", "別重造輪子", "manage_skill"] {
            assert!(
                SKILL_SELF_IMPROVEMENT_SKILL_CONTENT.contains(needle),
                "skill-self-improvement 缺『{needle}』"
            );
        }
    }

    #[test]
    fn script_schedule_skill_covers_contract_points() {
        for needle in [
            "create_script_schedule",
            "SCHEDULE_STATE_DIR",
            "NO_CHANGE",
            "逾時",
            "人類可讀的〈回覆語言〉",
            "scheduleId",
            "待審查",
        ] {
            assert!(
                SCRIPT_SCHEDULE_SKILL_CONTENT.contains(needle),
                "script-schedules skill 缺『{needle}』"
            );
        }
    }

    #[test]
    fn tool_factory_request_skill_covers_contract_points() {
        for needle in [
            "request_tool",
            "主動認出機會",
            "他們不會",
            "觸發訊號",
            "不要」做工具",
            "一次性問題",
            "得到同意",
            "這一次」要花一點時間",
            "沙箱",
            "search_tools",
            "adopt_tool",
            "params",
            "set_tool_params",
        ] {
            assert!(
                TOOL_FACTORY_REQUEST_SKILL_CONTENT.contains(needle),
                "tool-factory-request skill 缺『{needle}』"
            );
        }
    }

    #[test]
    fn tool_factory_request_skill_is_seeded_and_faces_the_family() {
        let registry = Registry::with_data_dir(None);
        let added = seed_default_skills(&registry);
        assert!(
            added
                .iter()
                .any(|name| name == TOOL_FACTORY_REQUEST_SKILL_NAME)
        );
        let request =
            find_skill(&registry, TOOL_FACTORY_REQUEST_SKILL_NAME).expect("request skill");
        assert!(request.enabled);
        assert!(!request.quarantined);
        assert!(request.content.contains("request_tool"));
        assert!(default_skill_names().contains(&TOOL_FACTORY_REQUEST_SKILL_NAME.to_string()));
        assert!(TOOL_FACTORY_REQUEST_SKILL_CONTENT.contains("使用者"));
        assert!(!TOOL_FACTORY_REQUEST_SKILL_CONTENT.contains("固定外殼"));
    }

    #[test]
    fn seeds_clitalk_management_mcp_once() {
        let registry = Registry::with_data_dir(None);
        assert!(registry.list_imported_mcps().is_empty());

        let added = seed_default_mcps(&registry);
        assert_eq!(added, vec![String::from(CLITALK_MANAGEMENT_MCP_NAME)]);

        let mcp = find_mcp(&registry, CLITALK_MANAGEMENT_MCP_NAME).expect("clitalk mcp");
        assert_eq!(mcp.name, CLITALK_MANAGEMENT_MCP_NAME);
        assert!(mcp.enabled);

        let added_again = seed_default_mcps(&registry);
        assert!(added_again.is_empty());
        assert_eq!(registry.list_imported_mcps().len(), 1);
    }

    #[test]
    fn dd_helper_skill_content_mentions_all_three_tools_and_anti_clauses() {
        for needle in [
            "discord_health",
            "discord_recent_events",
            "send_discord_message",
            "不可廣播",
            "回報工具實際回傳",
        ] {
            assert!(
                DD_HELPER_SKILL_CONTENT.contains(needle) || dd_helper_has_equivalent_phrase(needle),
                "dd-helper skill 缺『{needle}』語意片段"
            );
        }
    }

    fn dd_helper_has_equivalent_phrase(needle: &str) -> bool {
        match needle {
            "不可廣播" => {
                DD_HELPER_SKILL_CONTENT.contains("廣播")
                    && DD_HELPER_SKILL_CONTENT.contains("反廣播")
            }
            "回報工具實際回傳" => {
                DD_HELPER_SKILL_CONTENT.contains("工具呼叫紀律")
                    && DD_HELPER_SKILL_CONTENT.contains("實際回傳")
            }
            _ => false,
        }
    }
}
