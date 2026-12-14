/// 任務完成時的驗證判定。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VerificationVerdict {
    NoEditsNoNeed,
    Verified,
    EditedUnverified,
}

const EDIT_TOOL_NAMES: &[&str] = &["Edit", "Write", "NotebookEdit"];

const EDIT_BASH_KEYWORDS: &[&str] = &["git commit", "git add"];

const VERIFY_BASH_KEYWORDS: &[&str] = &[
    "cargo test",
    "cargo build",
    "cargo check",
    "node --check",
    "npm test",
    "npm run test",
    "pytest",
    "go test",
    "make test",
];

/// 取一條 compact 證據字串的工具名（冒號前半段；無冒號則整段）。
fn evidence_tool_name(evidence: &str) -> &str {
    evidence.split(':').next().unwrap_or(evidence)
}

/// 一條證據是否算「有改動」：Edit 家族工具，或 Bash 命中改動關鍵字。
fn is_edit_evidence(evidence: &str) -> bool {
    let name = evidence_tool_name(evidence);
    if EDIT_TOOL_NAMES.contains(&name) {
        return true;
    }
    if name == "Bash" {
        let lower = evidence.to_lowercase();
        return EDIT_BASH_KEYWORDS.iter().any(|kw| lower.contains(kw));
    }
    false
}

/// 一條證據是否為 Bash 驗證動作（命中驗證關鍵字表）。
fn is_verify_bash_evidence(evidence: &str) -> bool {
    if evidence_tool_name(evidence) != "Bash" {
        return false;
    }
    let lower = evidence.to_lowercase();
    VERIFY_BASH_KEYWORDS.iter().any(|kw| lower.contains(kw))
}

/// 取 Edit 家族證據中的 file_path（冒號後半段）；不是 Edit 家族或取不到則回 `None`。
fn edit_evidence_path(evidence: &str) -> Option<&str> {
    let (name, rest) = evidence.split_once(':')?;
    if EDIT_TOOL_NAMES.contains(&name) && !rest.is_empty() {
        Some(rest)
    } else {
        None
    }
}

/// 一條證據是否為對 `path` 的 Read 讀回（雙向前綴比對）。
fn is_read_back_of(evidence: &str, path: &str) -> bool {
    let Some((name, rest)) = evidence.split_once(':') else {
        return false;
    };
    name == "Read" && !rest.is_empty() && (path.starts_with(rest) || rest.starts_with(path))
}

/// 規則式分類器（純函式、不會 panic）：沒有改動回 `NoEditsNoNeed`；
/// 每筆改動之後都有驗證（Bash 驗證指令或對同檔的 Read）回 `Verified`；任一筆缺驗證回 `EditedUnverified`。
pub fn verification_verdict(evidence: &[String]) -> VerificationVerdict {
    let mut any_edit = false;
    for (idx, item) in evidence.iter().enumerate() {
        if !is_edit_evidence(item) {
            continue;
        }
        any_edit = true;
        let after = &evidence[idx + 1..];
        let verified_after = after.iter().any(|later| {
            is_verify_bash_evidence(later)
                || edit_evidence_path(item)
                    .map(|path| is_read_back_of(later, path))
                    .unwrap_or(false)
        });
        if !verified_after {
            return VerificationVerdict::EditedUnverified;
        }
    }
    if any_edit {
        VerificationVerdict::Verified
    } else {
        VerificationVerdict::NoEditsNoNeed
    }
}

/// [`verification_verdict`] 的防禦性包裝：以 `catch_unwind` 攔截 panic，出錯時回 `NoEditsNoNeed` 並印一行訊息。
pub fn safe_verification_verdict(evidence: &[String]) -> VerificationVerdict {
    let owned = evidence.to_vec();
    match std::panic::catch_unwind(move || verification_verdict(&owned)) {
        Ok(verdict) => verdict,
        Err(_) => {
            eprintln!(
                "[verify_gate] verification_verdict panicked unexpectedly; \
                 falling back to NoEditsNoNeed (fail-open, task completion unaffected)"
            );
            VerificationVerdict::NoEditsNoNeed
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn evidence(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn no_edits_no_need_for_empty_or_read_only_evidence() {
        assert_eq!(
            verification_verdict(&evidence(&[])),
            VerificationVerdict::NoEditsNoNeed
        );
        assert_eq!(
            verification_verdict(&evidence(&["Read:src/lib.rs", "Grep", "Bash:ls -la"])),
            VerificationVerdict::NoEditsNoNeed
        );
    }

    #[test]
    fn verified_when_test_command_follows_edit() {
        assert_eq!(
            verification_verdict(&evidence(&["Edit:src/lib.rs", "Bash:cargo test"])),
            VerificationVerdict::Verified
        );
    }

    #[test]
    fn verified_when_read_back_follows_edit() {
        assert_eq!(
            verification_verdict(&evidence(&["Write:src/lib.rs", "Read:src/lib.rs"])),
            VerificationVerdict::Verified
        );
    }

    #[test]
    fn edited_unverified_when_no_verification_at_all() {
        assert_eq!(
            verification_verdict(&evidence(&["Edit:src/lib.rs"])),
            VerificationVerdict::EditedUnverified
        );
    }

    #[test]
    fn edited_unverified_when_verification_precedes_the_edit_wrong_order() {
        assert_eq!(
            verification_verdict(&evidence(&["Bash:cargo test", "Edit:src/lib.rs"])),
            VerificationVerdict::EditedUnverified
        );
    }

    #[test]
    fn edited_unverified_when_later_edit_lacks_its_own_verification() {
        assert_eq!(
            verification_verdict(&evidence(&[
                "Edit:src/a.rs",
                "Bash:cargo test",
                "Edit:src/b.rs",
            ])),
            VerificationVerdict::EditedUnverified
        );
    }

    #[test]
    fn git_commit_counts_as_edit_evidence_via_bash_keyword() {
        assert_eq!(
            verification_verdict(&evidence(&["Bash:git add -A", "Bash:git commit -m x"])),
            VerificationVerdict::EditedUnverified
        );
    }

    #[test]
    fn safe_verification_verdict_matches_pure_function_on_normal_input() {
        let cases: Vec<Vec<String>> = vec![
            evidence(&[]),
            evidence(&["Edit:src/lib.rs"]),
            evidence(&["Edit:src/lib.rs", "Bash:cargo test"]),
        ];
        for case in cases {
            assert_eq!(
                safe_verification_verdict(&case),
                verification_verdict(&case)
            );
        }
    }
}
