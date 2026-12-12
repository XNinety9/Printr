//! Règles du destinataire qui ne dépendent que de l'heure : les heures calmes.

use chrono::{DateTime, Duration, NaiveTime, TimeZone, Utc};

use super::Rules;

pub fn parse_time(text: &str) -> Option<NaiveTime> {
    NaiveTime::parse_from_str(text.trim(), "%H:%M").ok()
}

/// Pendant les heures calmes, l'heure (UTC) à laquelle elles finissent ; `None` en dehors, ou si
/// elles ne sont pas réglées. La période peut passer minuit (21:00 → 08:00).
pub fn quiet_until<Tz: TimeZone>(rules: &Rules, now: &DateTime<Tz>) -> Option<DateTime<Utc>> {
    let from = parse_time(rules.quiet_from.as_deref()?)?;
    let to = parse_time(rules.quiet_to.as_deref()?)?;
    if from == to {
        return None;
    }
    let time = now.time();
    let inside = if from < to { time >= from && time < to } else { time >= from || time < to };
    if !inside {
        return None;
    }
    // Prochaine occurrence de `to` : aujourd'hui, ou demain si elle est déjà passée.
    let tz = now.timezone();
    let mut day = now.date_naive();
    if time >= to {
        day = day.succ_opt()?;
    }
    // Changement d'heure : une heure qui n'existe pas ce jour-là est prise une heure plus tard.
    let local = day.and_time(to);
    let end = tz
        .from_local_datetime(&local)
        .earliest()
        .or_else(|| tz.from_local_datetime(&(local + Duration::hours(1))).earliest())?;
    Some(end.with_timezone(&Utc))
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono_tz::Europe::Paris;

    fn rules(from: &str, to: &str) -> Rules {
        Rules { quiet_from: Some(from.into()), quiet_to: Some(to.into()), ..Rules::default() }
    }

    fn at(y: i32, m: u32, d: u32, h: u32, min: u32) -> DateTime<chrono_tz::Tz> {
        Paris.with_ymd_and_hms(y, m, d, h, min, 0).unwrap()
    }

    #[test]
    fn across_midnight() {
        let r = rules("21:00", "08:00");
        assert_eq!(quiet_until(&r, &at(2026, 11, 13, 20, 59)), None);
        assert_eq!(quiet_until(&r, &at(2026, 11, 13, 21, 0)), Some(at(2026, 11, 14, 8, 0).with_timezone(&Utc)));
        assert_eq!(quiet_until(&r, &at(2026, 11, 14, 3, 0)), Some(at(2026, 11, 14, 8, 0).with_timezone(&Utc)));
        assert_eq!(quiet_until(&r, &at(2026, 11, 14, 8, 0)), None);
    }

    #[test]
    fn within_a_day() {
        let r = rules("13:00", "15:30");
        assert_eq!(quiet_until(&r, &at(2026, 11, 13, 12, 0)), None);
        assert_eq!(quiet_until(&r, &at(2026, 11, 13, 14, 0)), Some(at(2026, 11, 13, 15, 30).with_timezone(&Utc)));
        assert_eq!(quiet_until(&r, &at(2026, 11, 13, 15, 30)), None);
    }

    #[test]
    fn not_set_or_invalid() {
        assert_eq!(quiet_until(&Rules::default(), &at(2026, 11, 13, 23, 0)), None);
        assert_eq!(quiet_until(&rules("21:00", "21:00"), &at(2026, 11, 13, 21, 0)), None);
        assert_eq!(quiet_until(&rules("25:00", "08:00"), &at(2026, 11, 13, 23, 0)), None);
    }

    #[test]
    fn daylight_saving() {
        // Nuit du 28 au 29 mars 2026 : 02:00 n'existe pas à Paris.
        let r = rules("23:00", "02:30");
        let end = quiet_until(&r, &at(2026, 3, 28, 23, 30)).unwrap();
        assert_eq!(end, at(2026, 3, 29, 3, 30).with_timezone(&Utc));
    }
}
