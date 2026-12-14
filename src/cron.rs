/// 解析後的 cron 運算式：每欄是一組允許值。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CronExpr {
    minutes: Vec<u32>,
    hours: Vec<u32>,
    doms: Vec<u32>,
    months: Vec<u32>,
    dows: Vec<u32>,
    dom_restricted: bool,
    dow_restricted: bool,
}

/// 解析 5 欄位 cron 字串（分 時 日 月 週）；格式錯誤回 `None`。
pub fn parse(expr: &str) -> Option<CronExpr> {
    let fields: Vec<&str> = expr.split_whitespace().collect();
    if fields.len() != 5 {
        return None;
    }
    Some(CronExpr {
        minutes: parse_field(fields[0], 0, 59)?,
        hours: parse_field(fields[1], 0, 23)?,
        doms: parse_field(fields[2], 1, 31)?,
        months: parse_field(fields[3], 1, 12)?,
        dows: parse_field(fields[4], 0, 6)?,
        dom_restricted: fields[2] != "*",
        dow_restricted: fields[4] != "*",
    })
}

/// 給定一個 Unix 秒時間點，回傳「之後」第一個符合的觸發時間（Unix 秒）。
/// `offset_min` 是當地時區相對 UTC 的分鐘偏移（UTC+8 = 480）。
/// 找不到（運算式無解如 2 月 30 日）→ `None`。
pub fn next_after(expr: &CronExpr, from_secs: i64, offset_min: i32) -> Option<i64> {
    let offset = i64::from(offset_min) * 60;
    let start = (from_secs - from_secs.rem_euclid(60)) + 60;
    const MAX_MINUTES: i64 = 366 * 24 * 60 * 4;
    for step in 0..MAX_MINUTES {
        let candidate = start + step * 60;
        let local = candidate + offset;
        let (month, day, hour, minute, dow) = civil_parts(local);
        if !expr.minutes.contains(&minute)
            || !expr.hours.contains(&hour)
            || !expr.months.contains(&month)
        {
            continue;
        }
        let dom_ok = expr.doms.contains(&day);
        let dow_ok = expr.dows.contains(&dow);
        let day_ok = match (expr.dom_restricted, expr.dow_restricted) {
            (true, true) => dom_ok || dow_ok,
            (true, false) => dom_ok,
            (false, true) => dow_ok,
            (false, false) => true,
        };
        if day_ok {
            return Some(candidate);
        }
    }
    None
}

/// 把單一欄位字串解析成允許值清單（已排序去重）；超範圍 / 格式錯 → `None`。
fn parse_field(spec: &str, min: u32, max: u32) -> Option<Vec<u32>> {
    let mut values = Vec::new();
    for part in spec.split(',') {
        let (range_part, step) = match part.split_once('/') {
            Some((range, step_str)) => (range, step_str.parse::<u32>().ok().filter(|s| *s > 0)?),
            None => (part, 1),
        };
        let (lo, hi) = if range_part == "*" {
            (min, max)
        } else if let Some((a, b)) = range_part.split_once('-') {
            (a.parse::<u32>().ok()?, b.parse::<u32>().ok()?)
        } else {
            let v = range_part.parse::<u32>().ok()?;
            (v, v)
        };
        if lo < min || hi > max || lo > hi {
            return None;
        }
        let mut value = lo;
        while value <= hi {
            values.push(value);
            value += step;
        }
    }
    if values.is_empty() {
        return None;
    }
    values.sort_unstable();
    values.dedup();
    Some(values)
}

/// 把「當地秒數」拆成 (月, 日, 時, 分, 週幾)。週幾 0=週日。
fn civil_parts(local_secs: i64) -> (u32, u32, u32, u32, u32) {
    let days = local_secs.div_euclid(86_400);
    let secs_of_day = local_secs.rem_euclid(86_400);
    let hour = (secs_of_day / 3600) as u32;
    let minute = ((secs_of_day % 3600) / 60) as u32;
    let dow = (days.rem_euclid(7) + 4).rem_euclid(7) as u32;
    let (_, month, day) = civil_from_days(days);
    (month, day, hour, minute, dow)
}

/// 由「自 1970-01-01 起的天數」還原民用日期 (年, 月, 日)。
pub(crate) fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as i64;
    (y + if m <= 2 { 1 } else { 0 }, m as u32, d)
}

#[cfg(test)]
mod tests {
    use super::*;

    const Y2024_UTC: i64 = 1_704_067_200;

    #[test]
    fn parses_and_rejects() {
        assert!(parse("0 9 * * *").is_some());
        assert!(parse("*/15 * * * *").is_some());
        assert!(parse("0 0 1 1 *").is_some());
        assert!(parse("bad").is_none());
        assert!(parse("60 * * * *").is_none());
        assert!(parse("0 9 * * 8").is_none());
    }

    #[test]
    fn daily_nine_am_utc() {
        let expr = parse("0 9 * * *").unwrap();
        let next = next_after(&expr, Y2024_UTC, 0).unwrap();
        assert_eq!(next, Y2024_UTC + 9 * 3600);
    }

    #[test]
    fn daily_nine_am_taiwan_offset() {
        let expr = parse("0 9 * * *").unwrap();
        let next = next_after(&expr, Y2024_UTC, 480).unwrap();
        assert_eq!(next, Y2024_UTC + 3600);
    }

    #[test]
    fn every_15_minutes() {
        let expr = parse("*/15 * * * *").unwrap();
        let next = next_after(&expr, Y2024_UTC, 0).unwrap();
        assert_eq!(next, Y2024_UTC + 15 * 60);
    }

    #[test]
    fn first_of_month() {
        let expr = parse("0 0 1 * *").unwrap();
        let next = next_after(&expr, Y2024_UTC, 0).unwrap();
        assert_eq!(next, Y2024_UTC + 31 * 86_400);
    }

    #[test]
    fn weekday_only_monday() {
        let expr = parse("0 0 * * 1").unwrap();
        let next = next_after(&expr, Y2024_UTC, 0).unwrap();
        assert_eq!(next, Y2024_UTC + 7 * 86_400);
    }

    #[test]
    fn dom_or_dow_union() {
        let expr = parse("0 0 15 * 0").unwrap();
        let next = next_after(&expr, Y2024_UTC, 0).unwrap();
        assert_eq!(next, Y2024_UTC + 6 * 86_400);
    }
}
