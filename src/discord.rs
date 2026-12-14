use serde::Serialize;

const DEFAULT_DISCORD_LIMIT: usize = 1900;

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DiscordMessage {
    pub kind: String,
    pub text: String,
}

pub fn prepare_discord_messages(input: &str, limit: Option<usize>) -> Vec<DiscordMessage> {
    let limit = limit
        .unwrap_or(DEFAULT_DISCORD_LIMIT)
        .clamp(200, DEFAULT_DISCORD_LIMIT);
    let normalized = convert_markdown_tables(input);
    split_message(&normalized, limit)
        .into_iter()
        .map(|text| DiscordMessage {
            kind: String::from("text"),
            text,
        })
        .collect()
}

pub fn split_message(input: &str, limit: usize) -> Vec<String> {
    let limit = limit.max(1);
    let mut parts = Vec::new();
    let mut current = String::new();

    for line in input.lines() {
        let candidate_len = current.len() + line.len() + usize::from(!current.is_empty());
        if candidate_len <= limit {
            if !current.is_empty() {
                current.push('\n');
            }
            current.push_str(line);
            continue;
        }

        if !current.is_empty() {
            parts.push(current);
            current = String::new();
        }

        if line.len() <= limit {
            current.push_str(line);
        } else {
            parts.extend(hard_split(line, limit));
        }
    }

    if !current.is_empty() {
        parts.push(current);
    }

    if parts.is_empty() {
        parts.push(String::new());
    }
    parts
}

pub fn convert_markdown_tables(input: &str) -> String {
    let lines = input.lines().collect::<Vec<_>>();
    let mut out = Vec::new();
    let mut index = 0;

    while index < lines.len() {
        if index + 1 < lines.len()
            && is_table_row(lines[index])
            && is_separator_row(lines[index + 1])
        {
            let headers = split_table_row(lines[index]);
            let mut rows = Vec::new();
            index += 2;
            while index < lines.len() && is_table_row(lines[index]) {
                rows.push(split_table_row(lines[index]));
                index += 1;
            }
            if !headers.is_empty() && !rows.is_empty() {
                out.push(render_text_table(&headers, &rows));
                continue;
            }
        }
        out.push(lines[index].to_string());
        index += 1;
    }

    out.join("\n")
}

fn render_text_table(headers: &[String], rows: &[Vec<String>]) -> String {
    let widths = column_widths(headers, rows);
    let mut out = Vec::new();
    out.push(String::from("```text"));
    out.push(render_table_line(headers, &widths));
    out.push(render_separator(&widths));
    for row in rows {
        out.push(render_table_line(row, &widths));
    }
    out.push(String::from("```"));
    out.join("\n")
}

fn render_table_line(cells: &[String], widths: &[usize]) -> String {
    let mut out = String::new();
    for (index, width) in widths.iter().enumerate() {
        if index > 0 {
            out.push_str("  ");
        }
        let cell = cells.get(index).map(String::as_str).unwrap_or("");
        out.push_str(cell);
        out.push_str(&" ".repeat(width.saturating_sub(cell.chars().count())));
    }
    out
}

fn render_separator(widths: &[usize]) -> String {
    widths
        .iter()
        .map(|width| "-".repeat(*width))
        .collect::<Vec<_>>()
        .join("  ")
}

fn column_widths(headers: &[String], rows: &[Vec<String>]) -> Vec<usize> {
    let columns = rows
        .iter()
        .map(Vec::len)
        .max()
        .unwrap_or(0)
        .max(headers.len());
    (0..columns)
        .map(|index| {
            let header_width = headers
                .get(index)
                .map(|cell| cell.chars().count())
                .unwrap_or(0);
            rows.iter()
                .filter_map(|row| row.get(index))
                .map(|cell| cell.chars().count())
                .max()
                .unwrap_or(0)
                .max(header_width)
        })
        .collect()
}

fn hard_split(input: &str, limit: usize) -> Vec<String> {
    let mut parts = Vec::new();
    let mut current = String::new();
    for ch in input.chars() {
        if current.len() + ch.len_utf8() > limit {
            parts.push(current);
            current = String::new();
        }
        current.push(ch);
    }
    if !current.is_empty() {
        parts.push(current);
    }
    parts
}

fn is_table_row(line: &str) -> bool {
    let trimmed = line.trim();
    trimmed.starts_with('|') && trimmed.ends_with('|') && trimmed.matches('|').count() >= 2
}

fn is_separator_row(line: &str) -> bool {
    let trimmed = line.trim().trim_matches('|');
    !trimmed.is_empty()
        && trimmed
            .chars()
            .all(|ch| matches!(ch, '-' | ':' | '|' | ' '))
        && trimmed.contains("---")
}

fn split_table_row(line: &str) -> Vec<String> {
    line.trim()
        .trim_matches('|')
        .split('|')
        .map(|cell| cell.trim().to_string())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::{convert_markdown_tables, prepare_discord_messages, split_message};

    #[test]
    fn splits_long_messages_without_exceeding_limit() {
        let parts = split_message("aaaaa\nbbbbb\ncccccccccc", 8);

        assert!(parts.iter().all(|part| part.len() <= 8));
        assert_eq!(parts, vec!["aaaaa", "bbbbb", "cccccccc", "cc"]);
    }

    #[test]
    fn converts_markdown_tables_to_code_block_tables() {
        let text = "Before\n| Train | Time |\n| --- | --- |\n| 3148 | 09:02 |\nAfter";
        let converted = convert_markdown_tables(text);

        assert!(converted.contains("```text"));
        assert!(converted.contains("Train  Time"));
        assert!(converted.contains("3148   09:02"));
        assert!(converted.contains("After"));
    }

    #[test]
    fn prepares_discord_messages_with_table_fallback() {
        let messages = prepare_discord_messages("| A | B |\n| --- | --- |\n| 1 | 2 |", Some(200));

        assert_eq!(messages.len(), 1);
        assert!(messages[0].text.contains("```text"));
    }
}
