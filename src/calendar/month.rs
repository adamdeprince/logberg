use std::{collections::BTreeMap, fmt::Write};

use anyhow::Result;
use chrono::{Datelike, Months, NaiveDate};
use rusqlite::Connection;

use crate::{
    model::{self, Record, Widget},
    public::{PageQuery, Site, esc, label, record_match, tr},
};

fn today(site: &Site) -> Result<NaiveDate> {
    let zone = match &site.settings.calendar_time_zone {
        Some(name) => jiff::tz::TimeZone::get(name)?,
        None => jiff::tz::TimeZone::system(),
    };
    Ok(jiff::Timestamp::now()
        .to_zoned(zone)
        .date()
        .to_string()
        .parse()?)
}

fn month_start(value: &str) -> Option<NaiveDate> {
    let date = format!("{value}-01");
    date.parse::<NaiveDate>()
        .ok()
        .filter(|parsed| parsed.to_string() == date)
}

// Return true when the grid replaces the ordinary record table.
pub(crate) fn render(
    out: &mut String,
    conn: &Connection,
    site: &Site,
    widget: &Widget,
    lang: &str,
    query: &PageQuery,
    detail: bool,
) -> Result<bool> {
    let placement = widget.placement_id();
    let key = if detail {
        "month".into()
    } else {
        format!("cal-{placement}")
    };
    let choice = query.views.get(&key).map(String::as_str);
    let requested = choice.and_then(month_start);
    let month = match choice {
        Some("list") => false,
        Some("current") => true,
        _ => requested.is_some() || widget.calendar_month_view,
    };
    let filter = if detail {
        query.q.as_deref().unwrap_or("")
    } else {
        ""
    };
    let mut params = url::form_urlencoded::Serializer::new(String::new());
    params.append_pair("lang", lang);
    if !filter.is_empty() {
        params.append_pair("q", filter);
    }
    if !detail {
        for (name, value) in &query.views {
            if name != &key
                && name.strip_prefix("cal-").is_some_and(model::identifier)
                && (matches!(value.as_str(), "list" | "current") || month_start(value).is_some())
            {
                params.append_pair(name, value);
            }
        }
    }
    let params = esc(&params.finish());
    let anchor = if detail {
        String::new()
    } else {
        format!("#widget-{placement}")
    };
    let url = |view: &str| {
        let pair = url::form_urlencoded::Serializer::new(String::new())
            .append_pair(&key, view)
            .finish();
        format!("?{params}&amp;{pair}{anchor}")
    };
    out.push_str(r#"<div class="calendar-toolbar"><div class="calendar-switch screen-only">"#);
    for (view, title, selected) in [("list", "List", !month), ("current", "Month", month)] {
        let title = tr(lang, title);
        if selected {
            write!(out, r#"<span aria-current="true">{title}</span>"#)?;
        } else {
            write!(out, r#"<a href="{}">{title}</a>"#, url(view))?;
        }
    }
    out.push_str("</div>");
    if !month {
        out.push_str("</div>");
        return Ok(false);
    }
    let today = today(site)?;
    let start = requested.unwrap_or_else(|| today.with_day(1).unwrap());
    let (months, weekdays) = names(lang);
    let title = format!("{} {}", months[start.month0() as usize], start.year());
    write!(
        out,
        r#"<strong class="calendar-title">{title}</strong><div class="calendar-nav screen-only">"#
    )?;
    for (target, name, text) in [
        (
            start.checked_sub_months(Months::new(1)),
            "Previous month",
            "‹",
        ),
        (Some(today), "Today", tr(lang, "Today")),
        (start.checked_add_months(Months::new(1)), "Next month", "›"),
    ] {
        if let Some(date) = target {
            write!(
                out,
                r#"<a href="{}" aria-label="{}">{text}</a>"#,
                url(&date.format("%Y-%m").to_string()),
                tr(lang, name)
            )?;
        }
    }
    out.push_str("</div></div>");
    let events = events(conn, site, widget, lang, filter, start)?;
    write!(
        out,
        r#"<div class="calendar-month"><table aria-label="{title}"><thead><tr>"#
    )?;
    for weekday in weekdays {
        let short: String = weekday.chars().take(3).collect();
        write!(
            out,
            r#"<th scope="col" aria-label="{weekday}">{short}</th>"#
        )?;
    }
    out.push_str("</tr></thead><tbody><tr>");
    let offset = start.weekday().num_days_from_sunday();
    for _ in 0..offset {
        out.push_str("<td></td>");
    }
    let mut agenda = String::new();
    let mut last = start;
    for day in std::iter::successors(Some(start), NaiveDate::succ_opt)
        .take_while(|day| day.month() == start.month())
    {
        last = day;
        if day != start && day.weekday() == chrono::Weekday::Sun {
            out.push_str("</tr><tr>");
        }
        let current = if day == today {
            r#" aria-current="date""#
        } else {
            ""
        };
        let number = format!(r#"<time datetime="{day}"{current}>{}</time>"#, day.day());
        out.push_str("<td>");
        if let Some(items) = events.get(&day) {
            let id = format!("events-{placement}-{day}");
            write!(
                out,
                r##"<a class="calendar-jump" href="#{id}">{number}</a><div class="calendar-cell">{number}<ul>{items}</ul></div>"##
            )?;
            write!(
                agenda,
                r#"<section id="{id}" tabindex="-1"><strong>{} {}</strong><ul>{items}</ul></section>"#,
                weekdays[day.weekday().num_days_from_sunday() as usize],
                day.day()
            )?;
        } else {
            out.push_str(&number);
        }
        out.push_str("</td>");
    }
    // A week has seven columns. Complete only the final partial week.
    for _ in last.weekday().num_days_from_sunday()..6 {
        out.push_str("<td></td>");
    }
    out.push_str("</tr></tbody></table>");
    if events.is_empty() {
        write!(out, "<p>{}</p>", tr(lang, "No events this month"))?;
    } else {
        write!(out, r#"<div class="calendar-agenda">{agenda}</div>"#)?;
    }
    out.push_str("</div>");
    Ok(true)
}

fn events(
    conn: &Connection,
    site: &Site,
    widget: &Widget,
    lang: &str,
    filter: &str,
    start: NaiveDate,
) -> Result<BTreeMap<NaiveDate, String>> {
    let mut statement = conn.prepare(
        "SELECT id,value FROM objects WHERE kind='record' AND json_extract(value,'$.widget') IN (SELECT value FROM json_each(?1))
         AND json_extract(value,'$.date') GLOB ?2
         ORDER BY json_extract(value,'$.date'),json_extract(value,'$.occurred_time'),id",
    )?;
    let mut rows = statement.query([
        &serde_json::to_string(widget.record_sources())?,
        &format!("{}-*", start.format("%Y-%m")),
    ])?;
    let filter = filter.to_lowercase();
    let mut events = BTreeMap::<NaiveDate, String>::new();
    while let Some(row) = rows.next()? {
        let id = row.get_ref(0)?.as_str()?;
        let record: Record = serde_json::from_str(row.get_ref(1)?.as_str()?)?;
        if !record_match(&record, site, lang, &filter) {
            continue;
        }
        let items = events.entry(record.date.parse()?).or_default();
        let time = record
            .occurred_time
            .as_deref()
            .unwrap_or_else(|| tr(lang, "All day"));
        write!(
            items,
            r#"<li><a href="/records/{id}?lang={lang}"><span>{}</span> {}"#,
            esc(time),
            label(site, &record.title, lang)
        )?;
        if widget.calendar_sources.len() > 1
            && let Some(name) = site.settings.calendars.get(&record.widget)
        {
            write!(items, "<small>{}</small>", label(site, name, lang))?;
        }
        if record.cancelled {
            write!(items, " · {}", tr(lang, "Cancelled"))?;
        }
        items.push_str("</a></li>");
    }
    Ok(events)
}

// Gregorian month numbers and Sunday-based weekday numbers index these labels.
pub(crate) fn names(lang: &str) -> ([&'static str; 12], [&'static str; 7]) {
    match lang.split('-').next() {
        Some("es") => (
            [
                "Enero",
                "Febrero",
                "Marzo",
                "Abril",
                "Mayo",
                "Junio",
                "Julio",
                "Agosto",
                "Septiembre",
                "Octubre",
                "Noviembre",
                "Diciembre",
            ],
            [
                "Domingo",
                "Lunes",
                "Martes",
                "Miércoles",
                "Jueves",
                "Viernes",
                "Sábado",
            ],
        ),
        Some("fr") => (
            [
                "Janvier",
                "Février",
                "Mars",
                "Avril",
                "Mai",
                "Juin",
                "Juillet",
                "Août",
                "Septembre",
                "Octobre",
                "Novembre",
                "Décembre",
            ],
            [
                "Dimanche", "Lundi", "Mardi", "Mercredi", "Jeudi", "Vendredi", "Samedi",
            ],
        ),
        _ => (
            [
                "January",
                "February",
                "March",
                "April",
                "May",
                "June",
                "July",
                "August",
                "September",
                "October",
                "November",
                "December",
            ],
            [
                "Sunday",
                "Monday",
                "Tuesday",
                "Wednesday",
                "Thursday",
                "Friday",
                "Saturday",
            ],
        ),
    }
}
