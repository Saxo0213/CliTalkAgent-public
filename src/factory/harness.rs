use serde_json::{Value, json};

use super::model::{PRIVACY_ROTATING, Privacy};

pub const BODY_MARKER: &str = "// ==== FACTORY BODY BELOW ====";

pub const IDENTITY_PREFIX: &str = "__identity_";

pub const COOKIE_MIN_LEN: usize = 12;

pub const PRIVACY_MARKER: &str = "[factory-privacy] ";

const PRIVACY_LINE_PREFIX: &str = "const __PRIVACY = Object.freeze(";

const HARNESS_HEAD: &str = r#"'use strict';
const fs = require('fs');
const path = require('path');
const __crypto = require('crypto');
"#;

const HARNESS_TAIL: &str = r#"
const __STATE_DIR = process.env.SCHEDULE_STATE_DIR;

// 遞迴凍結物件，回傳同一個物件。
function __freeze(value) {
  if (value && typeof value === 'object') {
    Object.values(value).forEach(__freeze);
    Object.freeze(value);
  }
  return value;
}
const params = (function () {
  let raw;
  try {
    raw = fs.readFileSync(path.join(__dirname, 'params.json'), 'utf8');
  } catch (e) {
    if (e && e.code === 'ENOENT') return __freeze({});
    throw e;
  }
  const parsed = JSON.parse(raw.replace(/^﻿/, ''));
  if (!parsed || typeof parsed !== 'object' || Array.isArray(parsed)) {
    throw new Error('params.json must contain a JSON object');
  }
  return __freeze(parsed);
})();

// 把 state 檔名轉成 state 目錄內的路徑。
function __safePath(name) {
  if (typeof name !== 'string' || name.length === 0) {
    throw new Error('state name must be a non-empty string');
  }
  const base = path.basename(name);
  if (base === '' || base === '.' || base === '..' || base.indexOf('/') !== -1 || base.indexOf('\\') !== -1) {
    throw new Error('invalid state name: ' + name);
  }
  return path.join(__STATE_DIR, base);
}

const __IDENTITY_PREFIX = '__identity_';
const __COOKIE_MIN_LEN = 12;
const __seenCookies = new Set();
function __rememberCookie(value) {
  let v = String(value).trim();
  if (v.length >= 2 && v[0] === '"' && v[v.length - 1] === '"') v = v.slice(1, -1);
  if (v.length >= __COOKIE_MIN_LEN) __seenCookies.add(v);
}
function __rememberCookieHeader(header) {
  String(header).split(';').forEach(function (pair) {
    const at = pair.indexOf('=');
    if (at !== -1) __rememberCookie(pair.slice(at + 1));
  });
}
function __rememberSetCookie(line) {
  const first = String(line).split(';')[0];
  const at = first.indexOf('=');
  if (at !== -1) __rememberCookie(first.slice(at + 1));
}
function __containsSeenCookie(text) {
  for (const v of __seenCookies) {
    if (text.indexOf(v) !== -1 || text.indexOf(JSON.stringify(v).slice(1, -1)) !== -1) return true;
  }
  return false;
}
function __refuseReserved(name) {
  if (typeof name === 'string' && path.basename(name).toLowerCase().indexOf(__IDENTITY_PREFIX) === 0) {
    throw new Error('state 名稱「' + name + '」屬於 rotatingIdentity 的保留檔；一般 state 使用其他名稱。');
  }
}

// 讀 state：回傳解析後的 JSON；不存在或無法解析回 null。
function stateRead(name) {
  __refuseReserved(name);
  try {
    return JSON.parse(fs.readFileSync(__safePath(name), 'utf8'));
  } catch (e) {
    return null;
  }
}

// 把 data 以 JSON 寫進 state 目錄；含本次 cookie 值的資料拒寫。
function stateWrite(name, data) {
  __refuseReserved(name);
  const text = JSON.stringify(data);
  if (typeof text === 'string' && __containsSeenCookie(text)) {
    throw new Error('stateWrite 拒絕寫入「' + name + '」：資料含有本次執行收送過的 cookie 值。cookie 只留在本次執行的記憶體；跨次身分一律經 rotatingIdentity 保存。');
  }
  fs.writeFileSync(__safePath(name), text);
}

// 保存跨次沿用的身分值（隱私等級 1 專用），超過 maxAgeDays 天就用 create() 換新。
async function rotatingIdentity(name, maxAgeDays, create) {
  if (__PRIVACY.level !== 1) {
    throw new Error('rotatingIdentity 屬於隱私等級 1（輪換身分）；這支工具宣告等級 ' + __PRIVACY.level + '（無痕），每次執行都是全新的訪客。');
  }
  if (name !== __PRIVACY.identityName) {
    throw new Error('rotatingIdentity 的 name 使用任務卡宣告的 identityName「' + __PRIVACY.identityName + '」。');
  }
  if (maxAgeDays !== __PRIVACY.maxAgeDays) {
    throw new Error('rotatingIdentity 的 maxAgeDays 使用任務卡宣告的 ' + __PRIVACY.maxAgeDays + ' 天。');
  }
  if (typeof create !== 'function') {
    throw new Error('rotatingIdentity 的 create 是產生新身分值的函式。');
  }
  const file = __safePath(__IDENTITY_PREFIX + name + '.json');
  const now = Date.now();
  let saved = null;
  try {
    saved = JSON.parse(fs.readFileSync(file, 'utf8'));
  } catch (e) {
    saved = null;
  }
  let value;
  if (saved && typeof saved.value === 'string' && saved.value.length > 0 &&
      typeof saved.createdAt === 'number' && saved.createdAt <= now &&
      now - saved.createdAt < maxAgeDays * 86400000) {
    value = saved.value;
  } else {
    value = await create();
    if (typeof value !== 'string' || value.length === 0) {
      throw new Error('rotatingIdentity 的 create() 回傳非空字串。');
    }
    fs.writeFileSync(file, JSON.stringify({ value: value, createdAt: now }));
  }
  __rememberCookie(value);
  return value;
}

// 輸出：把要投遞的文字印到 stdout（唯一投遞面）。
function emit(text) {
  console.log(text);
}

// 安靜：印出 NO_CHANGE，這一次不投遞。
function silent() {
  console.log('NO_CHANGE');
}

const __fetch = globalThis.fetch;
function __where(input) {
  try {
    const u = new URL(String((input && input.url) || input));
    return u.origin + u.pathname;
  } catch (e) {
    return '(invalid url)';
  }
}
function __noteOutgoingCookies(input, init) {
  try {
    if (input && typeof input === 'object' && input.headers && typeof input.headers.get === 'function') {
      const sent = input.headers.get('cookie');
      if (sent) __rememberCookieHeader(sent);
    }
    if (init && init.headers) {
      const sent = new Headers(init.headers).get('cookie');
      if (sent) __rememberCookieHeader(sent);
    }
  } catch (e) {}
}
function __noteIncomingCookies(res) {
  try {
    if (res && res.headers && typeof res.headers.getSetCookie === 'function') {
      res.headers.getSetCookie().forEach(__rememberSetCookie);
    }
  } catch (e) {}
}
globalThis.fetch = async function (input, init) {
  __noteOutgoingCookies(input, init);
  try {
    const res = await __fetch(input, init);
    __noteIncomingCookies(res);
    if (!res.ok) console.error('[fetch] HTTP ' + res.status + ' ' + __where(input));
    return res;
  } catch (e) {
    const cause = e && e.cause;
    const detail = cause ? ' (' + (cause.code || cause.message) + ')' : '';
    console.error('[fetch] ' + ((e && e.message) || e) + detail + ' ' + __where(input));
    throw e;
  }
};

process.on('exit', function () {
  if (__seenCookies.size === 0) return;
  const observed = [];
  const add = function (text) {
    observed.push({ sha256: __crypto.createHash('sha256').update(text, 'utf8').digest('hex'), bytes: Buffer.byteLength(text, 'utf8') });
  };
  __seenCookies.forEach(function (v) {
    add(v);
    const escaped = JSON.stringify(v).slice(1, -1);
    if (escaped !== v) add(escaped);
  });
  const line = '[factory-privacy] ' + JSON.stringify({ observed: observed }) + '\n';
  try {
    fs.writeSync(2, line);
  } catch (e) {
    try { process.stderr.write(line); } catch (e2) {}
  }
});

// ==== FACTORY BODY BELOW ===="#;

/// 產生外殼內嵌的隱私設定那一行（只帶等級、身分名稱與天數）。
fn privacy_line(privacy: &Privacy) -> String {
    let rotating = privacy.level == PRIVACY_ROTATING;
    let name = if rotating {
        json!(privacy.identity_name)
    } else {
        Value::Null
    };
    let days = if rotating {
        json!(privacy.max_age_days)
    } else {
        Value::Null
    };
    format!(
        "{PRIVACY_LINE_PREFIX}{{\"level\":{level},\"identityName\":{name},\"maxAgeDays\":{days}}});",
        level = privacy.level,
    )
}

/// 依任務卡的隱私設定組出完整外殼（以 [`BODY_MARKER`] 結尾）。
pub fn harness_preamble(privacy: &Privacy) -> String {
    format!("{HARNESS_HEAD}{}\n{HARNESS_TAIL}", privacy_line(privacy))
}

/// 把程式本體夾進等級 0（無痕）的外殼（測試用）。
#[cfg(test)]
pub fn compose_run_js(body: &str) -> String {
    compose_run_js_with(body, &Privacy::default())
}

/// 把程式本體夾進內嵌任務卡隱私設定的外殼，組成完整的 `run.js`（以外殼開頭、以換行結尾）。
pub fn compose_run_js_with(body: &str, privacy: &Privacy) -> String {
    format!("{}\n{body}\n", harness_preamble(privacy))
}

/// 從完整 `run.js` 取出程式本體（標記行之後的部分）。外殼不完整（不是以固定外殼開頭）→ `None`。
pub fn split_body(run_js: &str) -> Option<&str> {
    let rest = run_js.strip_prefix(HARNESS_HEAD)?;
    let (line, rest) = rest.split_once('\n')?;
    if !line.starts_with(PRIVACY_LINE_PREFIX) {
        return None;
    }
    let rest = rest.strip_prefix(HARNESS_TAIL)?;
    Some(rest.strip_prefix('\n').unwrap_or(rest))
}

/// 輪換身分的 state 檔名。
pub fn identity_file_name(identity_name: &str) -> String {
    format!("{IDENTITY_PREFIX}{identity_name}.json")
}

/// 從 agent 輸出抽出第一個 fenced code block 的內容（```、```js、```json 皆可）。找不到 → `None`。
pub fn extract_block(output: &str) -> Option<String> {
    let mut in_block = false;
    let mut body: Vec<&str> = Vec::new();
    for line in output.lines() {
        let trimmed = line.trim_start();
        if !in_block {
            if trimmed.starts_with("```") {
                in_block = true;
            }
        } else if trimmed.starts_with("```") {
            return Some(body.join("\n"));
        } else {
            body.push(line);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preamble_exposes_three_channels_and_ends_with_marker() {
        let preamble = harness_preamble(&Privacy::default());
        for needle in [
            "const params",
            "params.json",
            "__dirname",
            "Object.freeze",
            "ENOENT",
            "function stateRead",
            "function stateWrite",
            "function rotatingIdentity",
            "function emit",
            "function silent",
            "NO_CHANGE",
            "SCHEDULE_STATE_DIR",
            "[fetch]",
            "getSetCookie",
            PRIVACY_MARKER.trim_end(),
        ] {
            assert!(preamble.contains(needle), "外殼缺少 {needle}");
        }
        assert!(preamble.ends_with(BODY_MARKER));
        assert!(HARNESS_TAIL.contains(&format!("'{IDENTITY_PREFIX}'")));
        assert!(HARNESS_TAIL.contains(&format!("__COOKIE_MIN_LEN = {COOKIE_MIN_LEN};")));
        assert!(!preamble.contains("有變化"));
    }

    #[test]
    fn privacy_level_is_embedded_from_the_task_card() {
        let incognito = harness_preamble(&Privacy::default());
        assert!(incognito.contains(
            r#"const __PRIVACY = Object.freeze({"level":0,"identityName":null,"maxAgeDays":null});"#
        ));
        let rotating = harness_preamble(&Privacy {
            level: PRIVACY_ROTATING,
            reason: String::from("來源要求同一位訪客"),
            identity_name: Some(String::from("visitor")),
            max_age_days: Some(7),
            observed_identifiers: vec![String::from("OBSERVED_SECRET_VALUE")],
        });
        assert!(rotating.contains(
            r#"const __PRIVACY = Object.freeze({"level":1,"identityName":"visitor","maxAgeDays":7});"#
        ));
        assert!(
            !rotating.contains("OBSERVED_SECRET_VALUE"),
            "觀察到的識別值不進外殼"
        );
    }

    #[test]
    fn compose_and_split_round_trip() {
        let body = "emit(params.city);";
        let js = compose_run_js(body);
        assert!(js.starts_with(&harness_preamble(&Privacy::default())));
        assert!(js.ends_with('\n'));
        assert_eq!(split_body(&js).map(str::trim_end), Some(body));
        let rotating = Privacy {
            level: PRIVACY_ROTATING,
            identity_name: Some(String::from("v")),
            max_age_days: Some(3),
            ..Privacy::default()
        };
        let js = compose_run_js_with(body, &rotating);
        assert_eq!(split_body(&js).map(str::trim_end), Some(body));
        assert!(split_body("console.log(1)").is_none());
        let tampered = js.replacen(PRIVACY_LINE_PREFIX, "const __OTHER = (", 1);
        assert!(split_body(&tampered).is_none());
    }

    #[test]
    fn extract_block_takes_first_fence() {
        let out = "VERDICT: BUILT\n```js\nemit(1);\n```\n```js\nother\n```";
        assert_eq!(extract_block(out).as_deref(), Some("emit(1);"));
        assert!(extract_block("VERDICT: BUILT\nno code").is_none());
        assert!(extract_block("```js\nunterminated").is_none());
    }
}
