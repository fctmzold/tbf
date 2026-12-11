use anyhow::{Context, Result};
use reqwest::Client;

use crate::twitch::retry::{Failure, check_http_status, classify_request, with_retry};
use crate::twitch::{sully, twitchtracker};

/// How precisely a tracker records a stream start.
///
/// The hidden-DVR scan window depends on it: second-precision starts sit
/// seconds from the real DVR start, while minute-precision labels can be
/// many minutes late (polling plus truncation).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StartPrecision {
    /// Second-precision start time (SullyGnome `started_at`).
    Exact,
    /// Minute-precision displayed label (StreamsCharts, TwitchTracker).
    MinuteLabel,
}

/// One recent stream from a StreamsCharts channel page.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrackerStream {
    /// Twitch broadcast ID from the stream page URL.
    pub id: u64,
    /// Displayed start label, for example `"03 Oct, 16:35"`.
    pub label: String,
    /// Start timestamp parsed from the label as UTC seconds.
    pub base_timestamp: i64,
    /// Precision of the recorded start, sizing the scan window.
    pub precision: StartPrecision,
}

/// Check whether a `title` attribute could be a tracker start label.
///
/// This is only a cheap prefilter for extraction (a comma, a colon, and a
/// month name); [`parse_tracker_time`] decides what really parses, so
/// tooltips without dates stay out while odd-but-valid dates get a chance.
///
/// # Arguments
///
/// * `label` - Candidate attribute text.
///
/// # Returns
///
/// `true` when the text looks date-like.
fn is_tracker_label(label: &str) -> bool {
    const MONTHS: &[&str] = &[
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    label.contains(',')
        && label.contains(':')
        && label
            .split(|cell: char| !cell.is_ascii_alphabetic())
            .any(|word| MONTHS.contains(&word))
}

/// Extract broadcast IDs with their page offsets, in first-seen order.
///
/// # Arguments
///
/// * `html` - Channel page HTML.
///
/// # Returns
///
/// Deduped `(offset, id)` pairs; non-numeric suffixes are skipped.
fn extract_ids_pos(html: &str) -> Vec<(usize, u64)> {
    let mut ids = Vec::new();
    for (offset, _) in html.match_indices("/streams/") {
        let rest = &html[offset + "/streams/".len()..];
        let digits: String = rest.chars().take_while(|c| c.is_numeric()).collect();
        if let Ok(id) = digits.parse::<u64>()
            && !ids.iter().any(|&(_, known): &(usize, u64)| known == id)
        {
            ids.push((offset, id));
        }
    }
    ids
}

/// Extract tracker start labels with their page offsets, in page order.
///
/// Both double- and single-quoted `title` attributes are read. Only
/// date-like values are kept; other tooltips (chart legends, subscription
/// notes) are ignored.
///
/// # Arguments
///
/// * `html` - Channel page HTML.
///
/// # Returns
///
/// Date-like `(offset, label)` pairs as displayed, newest first as listed.
fn extract_labels_pos(html: &str) -> Vec<(usize, String)> {
    let mut labels = Vec::new();
    for (prefix, closing) in [("title=\"", '"'), ("title='", '\'')] {
        for (offset, _) in html.match_indices(prefix) {
            let rest = &html[offset + prefix.len()..];
            if let Some(end) = rest.find(closing) {
                let label = &rest[..end];
                if is_tracker_label(label) {
                    labels.push((offset, label.to_string()));
                }
            }
        }
    }
    labels.sort_by_key(|(offset, _)| *offset);
    labels
}

/// Extract broadcast IDs from `/streams/<digits>` links, in first-seen order.
///
/// # Arguments
///
/// * `html` - Channel page HTML.
///
/// # Returns
///
/// Deduped numeric IDs; non-numeric suffixes are skipped.
///
/// # Examples
///
/// ```
/// use tbf_new::twitch::tracker::extract_stream_ids;
///
/// let html = concat!(
///     r#"<button data-custom-href="https://streamscharts.com/channels/u/streams/11"></button>"#,
///     r#"<button data-custom-href="https://streamscharts.com/channels/u/streams/11"></button>"#,
///     r#"<button data-custom-href="https://streamscharts.com/channels/u/streams/22"></button>"#,
/// );
/// assert_eq!(extract_stream_ids(html), [11, 22]);
/// ```
pub fn extract_stream_ids(html: &str) -> Vec<u64> {
    extract_ids_pos(html)
        .into_iter()
        .map(|(_, id)| id)
        .collect()
}

/// Extract tracker start labels from `title` attributes, in page order.
///
/// Only minute-precision labels are kept; other tooltips (chart legends,
/// subscription notes) are ignored.
///
/// # Arguments
///
/// * `html` - Channel page HTML.
///
/// # Returns
///
/// Date-like labels as displayed, newest first as listed.
///
/// # Examples
///
/// ```
/// use tbf_new::twitch::tracker::extract_stream_labels;
///
/// let html = r#"<span title="03 Oct, 16:35">x</span><span title="Growth of stuff">y</span>"#;
/// assert_eq!(extract_stream_labels(html), ["03 Oct, 16:35"]);
/// ```
pub fn extract_stream_labels(html: &str) -> Vec<String> {
    extract_labels_pos(html)
        .into_iter()
        .map(|(_, label)| label)
        .collect()
}

/// Parse a tracker start label as a UTC timestamp, inferring the year.
///
/// Day padding is flexible (`"3 Oct, 16:35"` works like `"03 Oct,
/// 16:35"`), and an explicit four-digit year (`"21 Sep 2026, 16:21"`) is
/// trusted as-is. Labels without a year or timezone are read as UTC in the
/// year containing `now`; ones more than a day in the future roll back one
/// year, so December streams stay in the past when `now` is in January.
///
/// # Arguments
///
/// * `label` - Displayed start, for example `"03 Oct, 16:35"`.
/// * `now` - Reference Unix time (usually the current time).
///
/// # Returns
///
/// UTC seconds, or `None` when the label does not parse.
///
/// # Examples
///
/// ```
/// use tbf_new::twitch::tracker::parse_tracker_time;
///
/// // 2026-10-03 16:35:00 UTC.
/// assert_eq!(
///     parse_tracker_time("03 Oct, 16:35", 1791139200),
///     Some(1791045300)
/// );
/// assert_eq!(
///     parse_tracker_time("3 Oct, 16:35", 1791139200),
///     Some(1791045300)
/// );
/// assert_eq!(
///     parse_tracker_time("21 Sep 2026, 16:21", 1791139200),
///     Some(1790007660)
/// );
/// assert_eq!(parse_tracker_time("not a date", 1791139200), None);
/// ```
pub fn parse_tracker_time(label: &str, now: i64) -> Option<i64> {
    use chrono::{Datelike, TimeZone, Utc};

    let (date, clock) = label.split_once(',')?;
    let mut clock = clock.split(':');
    let hour: u32 = clock.next()?.trim().parse().ok()?;
    let minute: u32 = clock.next()?.trim().parse().ok()?;
    if clock.next().is_some() {
        return None;
    }
    let mut parts = date.split_whitespace();
    let day: u32 = parts.next()?.parse().ok()?;
    let month = month_number(parts.next()?)?;
    let explicit_year: Option<i32> = match parts.next() {
        None => None,
        Some(raw) => {
            if raw.len() != 4 {
                return None;
            }
            let year: i32 = raw.parse().ok()?;
            if !(2000..=2100).contains(&year) {
                return None;
            }
            Some(year)
        }
    };
    if parts.next().is_some() {
        return None;
    }

    if let Some(year) = explicit_year {
        return build_timestamp(year, month, day, hour, minute);
    }
    let year = Utc.timestamp_opt(now, 0).single()?.year();
    let stamped = build_timestamp(year, month, day, hour, minute)?;
    if stamped.saturating_sub(now) > 86_400 {
        build_timestamp(year - 1, month, day, hour, minute)
    } else {
        Some(stamped)
    }
}

/// Month abbreviation to month number.
///
/// # Arguments
///
/// * `month` - Three-letter English abbreviation.
///
/// # Returns
///
/// Month number, or `None` for anything else.
fn month_number(month: &str) -> Option<u32> {
    match month {
        "Jan" => Some(1),
        "Feb" => Some(2),
        "Mar" => Some(3),
        "Apr" => Some(4),
        "May" => Some(5),
        "Jun" => Some(6),
        "Jul" => Some(7),
        "Aug" => Some(8),
        "Sep" => Some(9),
        "Oct" => Some(10),
        "Nov" => Some(11),
        "Dec" => Some(12),
        _ => None,
    }
}

/// Build a UTC timestamp, rejecting out-of-range dates.
///
/// # Arguments
///
/// * `year` - Full year.
/// * `month` - Month number.
/// * `day` - Day of month.
/// * `hour` - Hour of day.
/// * `minute` - Minute of hour.
///
/// # Returns
///
/// Unix seconds, or `None` for impossible dates like February 31st.
fn build_timestamp(year: i32, month: u32, day: u32, hour: u32, minute: u32) -> Option<i64> {
    chrono::NaiveDate::from_ymd_opt(year, month, day)?
        .and_hms_opt(hour, minute, 0)
        .map(|moment| moment.and_utc().timestamp())
}

/// Parse a StreamsCharts channel page into recent streams.
///
/// Each broadcast ID pairs with the first date label after it (rows list
/// links before their airtime), so stray tooltips elsewhere on the page
/// cannot misalign the pairing. Rows without a later parsable label are
/// skipped.
///
/// # Arguments
///
/// * `html` - Channel page HTML.
/// * `now` - Reference Unix time for inferring label years.
///
/// # Returns
///
/// Recent streams with parsed base timestamps.
///
/// # Examples
///
/// ```
/// use tbf_new::twitch::tracker::parse_channel_streams;
///
/// let html = concat!(
///     r#"<button data-custom-href="https://streamscharts.com/channels/u/streams/11"></button>"#,
///     r#"<span title="03 Oct, 16:35">03 Oct, 16:35</span>"#,
/// );
/// let streams = parse_channel_streams(html, 1791139200);
/// assert_eq!(streams.len(), 1);
/// assert_eq!(streams[0].id, 11);
/// assert_eq!(streams[0].base_timestamp, 1791045300);
/// ```
pub fn parse_channel_streams(html: &str, now: i64) -> Vec<TrackerStream> {
    let ids = extract_ids_pos(html);
    let mut labels = extract_labels_pos(html).into_iter().peekable();
    let mut ordered = Vec::new();
    for (index, (id_pos, id)) in ids.iter().enumerate() {
        // Drop headers and tooltips up to this row; the airtime is the first
        // label after the row's links but before the next row's links, so a
        // row without its own label cannot steal its neighbor's.
        while matches!(labels.peek(), Some((pos, _)) if *pos <= *id_pos) {
            labels.next();
        }
        let next_id_pos = ids.get(index + 1).map(|(pos, _)| *pos);
        let Some((label_pos, _)) = labels.peek() else {
            break;
        };
        if next_id_pos.is_some_and(|next| *label_pos >= next) {
            continue;
        }
        let Some((_, label)) = labels.next() else {
            break;
        };
        if let Some(base_timestamp) = parse_tracker_time(&label, now) {
            ordered.push(TrackerStream {
                id: *id,
                label,
                base_timestamp,
                precision: StartPrecision::MinuteLabel,
            });
        }
    }
    ordered
}

/// StreamsCharts channel page URL for a login.
///
/// # Arguments
///
/// * `base_url` - Site root (the public site, or a loopback server in tests).
/// * `username` - Channel login name.
///
/// # Returns
///
/// Channel overview URL holding the last-streams table.
fn channel_url(base_url: &str, username: &str) -> String {
    format!("{}/channels/{username}", base_url.trim_end_matches('/'))
}

/// Fetch recent streams from a StreamsCharts channel page.
///
/// A 404 means the channel is not tracked and yields an empty list; other
/// failures are errors. Callers treat fetch problems as a best-effort
/// fallback: public listings still stand when the tracker is unreachable.
///
/// # Arguments
///
/// * `client` - Shared HTTP client.
/// * `base_url` - Site root, so tests can point at a loopback server.
/// * `username` - Channel login name (already lowercased).
/// * `cookies` - Cookie header value for bot-guarded pages, if configured.
///
/// # Returns
///
/// Recent streams, newest first.
///
/// # Errors
///
/// Returns an error when the request fails at the transport level or a
/// non-404 status arrives.
/// Fetch one tracker page body with retries.
///
/// # Arguments
///
/// * `client` - Shared HTTP client.
/// * `url` - Page URL to fetch.
/// * `cookies` - Cookie header value for bot-guarded pages, if configured.
/// * `site` - Tracker name used in error messages.
/// * `username` - Channel login name, used in error messages.
///
/// # Returns
///
/// Raw page body; empty when the site answers 404 (unknown channel).
///
/// # Errors
///
/// Returns an error when the request fails at the transport level or a
/// non-404 status arrives.
pub(crate) async fn fetch_tracker_page(
    client: &Client,
    url: &str,
    cookies: Option<&str>,
    site: &str,
    username: &str,
) -> Result<String> {
    with_retry(
        || async {
            let request = with_tracker_cookies(client.get(url), cookies)?;
            let response = request.send().await.map_err(classify_request)?;
            if response.status() == reqwest::StatusCode::NOT_FOUND {
                return Ok(String::new());
            }
            check_http_status(response.status())?;
            response.text().await.map_err(|error| {
                (
                    Failure::Permanent,
                    anyhow::anyhow!("Failed to read {site} page: {error}"),
                )
            })
        },
        3,
    )
    .await
    .with_context(|| format!("{site} request for '{username}' failed"))
}

pub async fn fetch_channel_streams_from(
    client: &Client,
    base_url: &str,
    username: &str,
    cookies: Option<&str>,
) -> Result<Vec<TrackerStream>> {
    let url = channel_url(base_url, username);
    let body = fetch_tracker_page(client, &url, cookies, "StreamsCharts", username).await?;
    let now = chrono::Utc::now().timestamp();
    Ok(parse_channel_streams(&body, now))
}

/// Fetch recent streams from the public StreamsCharts site.
///
/// See [`fetch_channel_streams_from`] for the 404 and error contract.
///
/// # Arguments
///
/// * `client` - Shared HTTP client.
/// * `username` - Channel login name (already lowercased).
/// * `cookies` - Cookie header value for bot-guarded pages, if configured.
///
/// # Returns
///
/// Recent streams, newest first.
///
/// # Errors
///
/// Returns an error when the request fails at the transport level or a
/// non-404 status arrives.
pub async fn fetch_channel_streams(
    client: &Client,
    username: &str,
    cookies: Option<&str>,
) -> Result<Vec<TrackerStream>> {
    fetch_channel_streams_from(client, "https://streamscharts.com", username, cookies).await
}

/// How far back the hidden-VOD history reaches, in calendar months.
pub const HISTORY_MONTHS: u32 = 3;

/// Oldest page of stream history fetched in one run.
///
/// StreamsCharts paginates its listing; this caps the walk so a pathological
/// channel cannot page forever. Twelve pages cover hundreds of streams,
/// far more than three months for any real schedule.
const MAX_HISTORY_PAGES: usize = 12;

/// Cutoff timestamp for stream history: three calendar months before `now`.
///
/// # Arguments
///
/// * `now` - Reference Unix time (usually the current time).
///
/// # Returns
///
/// Unix seconds; streams at or after this are in history. Falls back to 92
/// days when the calendar date does not exist.
///
/// # Examples
///
/// ```
/// use tbf_new::twitch::tracker::history_cutoff;
///
/// // Three calendar months before 2026-10-04.
/// assert_eq!(
///     chrono::DateTime::from_timestamp(history_cutoff(1791139200), 0)
///         .expect("in range")
///         .format("%Y-%m-%d")
///         .to_string(),
///     "2026-07-04"
/// );
/// ```
pub fn history_cutoff(now: i64) -> i64 {
    history_cutoff_months(now, HISTORY_MONTHS)
}

/// Cutoff timestamp for stream history: `months` calendar months before `now`.
///
/// # Arguments
///
/// * `now` - Reference Unix time (usually the current time).
/// * `months` - Calendar months of history to keep.
///
/// # Returns
///
/// Unix seconds; streams at or after this are in history. Falls back to
/// roughly 31 days per month when the calendar date does not exist.
///
/// # Examples
///
/// ```
/// use tbf_new::twitch::tracker::history_cutoff_months;
///
/// // Six calendar months before 2026-10-04.
/// assert_eq!(
///     chrono::DateTime::from_timestamp(history_cutoff_months(1791139200, 6), 0)
///         .expect("in range")
///         .format("%Y-%m-%d")
///         .to_string(),
///     "2026-04-04"
/// );
/// assert_eq!(history_cutoff_months(1791139200, 0), 1791072000);
/// ```
pub fn history_cutoff_months(now: i64, months: u32) -> i64 {
    use chrono::{TimeZone, Utc};
    let day_ago = i64::from(months).saturating_mul(31 * 86_400);
    let Some(now_utc) = Utc.timestamp_opt(now, 0).single() else {
        return now.saturating_sub(day_ago);
    };
    now_utc
        .date_naive()
        .checked_sub_months(chrono::Months::new(months))
        .and_then(|date| {
            date.and_hms_opt(0, 0, 0)
                .map(|day| day.and_utc().timestamp())
        })
        .unwrap_or_else(|| now.saturating_sub(day_ago))
}

/// StreamsCharts stream listing URL for a login and page.
///
/// The first page holds the newest streams; later pages append `?page=N`.
/// The listing renders the same last-streams table as the channel overview,
/// so the same parser reads both.
///
/// # Arguments
///
/// * `base_url` - Site root (the public site, or a loopback server in tests).
/// * `username` - Channel login name.
/// * `page` - One-based page number.
///
/// # Returns
///
/// Listing page URL.
fn history_page_url(base_url: &str, username: &str, page: usize) -> String {
    let base = format!(
        "{}/channels/{username}/streams",
        base_url.trim_end_matches('/')
    );
    if page <= 1 {
        base
    } else {
        format!("{base}?page={page}")
    }
}

/// Attach tracker cookies to a request builder.
///
/// Cookies come from `--cookies`/`TBF_COOKIES` (typically a `cf_clearance`
/// value copied from a browser) and unlock bot-guarded listing pages. They
/// are only ever attached here, never to Twitch or CDN requests.
///
/// # Arguments
///
/// * `request` - Request under construction.
/// * `cookies` - Cookie header value, if configured.
///
/// # Returns
///
/// The builder, with a `Cookie` header when cookies were supplied.
///
/// # Errors
///
/// Returns a permanent error for malformed cookie values, which retries
/// cannot fix and must never be logged (the value is a session credential).
pub(crate) fn with_tracker_cookies(
    request: reqwest::RequestBuilder,
    cookies: Option<&str>,
) -> std::result::Result<reqwest::RequestBuilder, (Failure, anyhow::Error)> {
    let Some(cookies) = cookies else {
        return Ok(request);
    };
    match reqwest::header::HeaderValue::from_str(cookies) {
        Ok(value) => Ok(request.header(reqwest::header::COOKIE, value)),
        Err(_) => Err((
            Failure::Permanent,
            anyhow::anyhow!("Invalid cookies value; expected \"name=value\" pairs"),
        )),
    }
}

/// Fetch one stream listing page.
///
/// A 404 (unknown channel, no more pages) yields an empty body; other
/// failures are errors. Pagination stops are decided by the caller from the
/// parsed content, not from statuses.
///
/// # Arguments
///
/// * `client` - Shared HTTP client.
/// * `url` - Page URL from [`history_page_url`].
/// * `username` - Channel login name, used in error messages.
/// * `cookies` - Cookie header value for bot-guarded pages, if configured.
///
/// # Returns
///
/// Raw page HTML, possibly empty.
///
/// # Errors
///
/// Returns an error when the request fails at the transport level or a
/// non-404 status arrives.
async fn fetch_history_page(
    client: &Client,
    url: &str,
    username: &str,
    cookies: Option<&str>,
) -> Result<String> {
    fetch_tracker_page(client, url, cookies, "StreamsCharts", username).await
}

/// A channel's stream history from StreamsCharts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChannelHistory {
    /// Streams at or after the cutoff, newest first, deduped by ID.
    pub streams: Vec<TrackerStream>,
    /// Listing pages successfully read before stopping.
    pub pages_walked: usize,
    /// Whether the bot-guarded listing fell back to the overview table.
    pub overview_fallback: bool,
    /// Whether the page cap stopped the walk before reaching the cutoff,
    /// so older history may exist beyond what was read.
    pub truncated_by_page_limit: bool,
}

/// Fetch a channel's stream history back to `since`.
///
/// Walks the StreamsCharts listing newest-first and stops at the first page
/// reaching older than `since`. When the listing itself is unreachable or
/// parses empty (bot protection answers those pages but not the overview),
/// falls back to the channel overview's recent table so newer hidden VODs
/// still resolve.
///
/// # Arguments
///
/// * `client` - Shared HTTP client.
/// * `base_url` - Site root, so tests can point at a loopback server.
/// * `username` - Channel login name (already lowercased).
/// * `since` - Earliest base timestamp to keep, from [`history_cutoff`].
/// * `cookies` - Cookie header value for bot-guarded pages, if configured.
///
/// # Returns
///
/// History with streams at or after `since`, newest first.
///
/// # Errors
///
/// Returns an error only when listing, empty-result fallback, and overview
/// all fail at the transport level or with a non-404 status.
pub async fn fetch_channel_history_from(
    client: &Client,
    base_url: &str,
    username: &str,
    since: i64,
    cookies: Option<&str>,
) -> Result<ChannelHistory> {
    let now = chrono::Utc::now().timestamp();
    let mut ordered: Vec<TrackerStream> = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let mut pages_walked = 0_usize;
    let mut stopped_early = false;
    for page in 1..=MAX_HISTORY_PAGES {
        let url = history_page_url(base_url, username, page);
        let body = match fetch_history_page(client, &url, username, cookies).await {
            Ok(body) => body,
            Err(error) if page == 1 => {
                // The listing may be bot-guarded while the overview is not;
                // degrade to the recent table instead of losing everything.
                // Six inputs would exceed the parameter limit, so the
                // fallback stays inline instead of becoming a helper.
                return fetch_channel_streams_from(client, base_url, username, cookies)
                    .await
                    .map(|streams| {
                        let streams: Vec<TrackerStream> = streams
                            .into_iter()
                            .filter(|stream| stream.base_timestamp >= since)
                            .collect();
                        ChannelHistory {
                            streams,
                            pages_walked: 0,
                            overview_fallback: true,
                            truncated_by_page_limit: false,
                        }
                    })
                    .with_context(|| {
                        format!("StreamsCharts history for '{username}' failed: {error:#}")
                    });
            }
            Err(_) => {
                stopped_early = true;
                break;
            }
        };
        pages_walked += 1;
        let parsed = parse_channel_streams(&body, now);
        let mut fresh = false;
        let mut reached_cutoff = body.is_empty();
        for stream in parsed {
            if !seen.insert(stream.id) {
                continue;
            }
            fresh = true;
            if stream.base_timestamp < since {
                reached_cutoff = true;
                continue;
            }
            ordered.push(stream);
        }
        if !fresh || reached_cutoff {
            stopped_early = true;
            break;
        }
    }
    if ordered.is_empty() {
        // Listing pages answered but held nothing parseable (changed markup
        // or an empty table): the overview table may still read fine.
        if let Ok(recent) = fetch_channel_streams_from(client, base_url, username, cookies).await {
            let streams: Vec<TrackerStream> = recent
                .into_iter()
                .filter(|stream| stream.base_timestamp >= since)
                .collect();
            if !streams.is_empty() {
                return Ok(ChannelHistory {
                    streams,
                    pages_walked,
                    overview_fallback: true,
                    truncated_by_page_limit: false,
                });
            }
        }
    }
    Ok(ChannelHistory {
        streams: ordered,
        pages_walked,
        overview_fallback: false,
        truncated_by_page_limit: !stopped_early,
    })
}

/// Fetch a channel's stream history from the public StreamsCharts site.
///
/// See [`fetch_channel_history_from`] for the pagination, fallback, and
/// error contract.
///
/// # Arguments
///
/// * `client` - Shared HTTP client.
/// * `username` - Channel login name (already lowercased).
/// * `since` - Earliest base timestamp to keep, from [`history_cutoff`].
/// * `cookies` - Cookie header value for bot-guarded pages, if configured.
///
/// # Returns
///
/// History with streams at or after `since`, newest first.
///
/// # Errors
///
/// Returns an error only when listing, empty-result fallback, and overview
/// all fail at the transport level or with a non-404 status.
pub async fn fetch_channel_history(
    client: &Client,
    username: &str,
    since: i64,
    cookies: Option<&str>,
) -> Result<ChannelHistory> {
    fetch_channel_history_from(
        client,
        "https://streamscharts.com",
        username,
        since,
        cookies,
    )
    .await
}

/// One tracker history source that can be selected or disabled.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrackerSource {
    /// SullyGnome streams table.
    Sullygnome,
    /// StreamsCharts listing and overview.
    Streamscharts,
    /// TwitchTracker listing page.
    Twitchtracker,
}

impl TrackerSource {
    /// Whether this source is enabled by a selection list.
    ///
    /// An empty selection enables every source.
    fn enabled(self, selected: &[TrackerSource]) -> bool {
        selected.is_empty() || selected.contains(&self)
    }
}

/// Site roots for the three tracker history sources.
#[derive(Debug, Clone, Copy)]
pub struct TrackerBases<'a> {
    /// SullyGnome root.
    pub sully: &'a str,
    /// StreamsCharts root.
    pub streamscharts: &'a str,
    /// TwitchTracker root.
    pub twitchtracker: &'a str,
    /// Selected sources; empty means all three.
    pub sources: &'a [TrackerSource],
}

/// Merged hidden-stream history from every tracker source.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HiddenHistory {
    /// Streams from all sources, deduped by ID, newest first.
    pub streams: Vec<TrackerStream>,
    /// Streams fetched from SullyGnome before merging.
    pub sully_count: usize,
    /// Streams fetched from StreamsCharts before merging.
    pub streamscharts_count: usize,
    /// Streams fetched from TwitchTracker before merging.
    pub twitchtracker_count: usize,
    /// Whether TwitchTracker was attempted at all. It is a rescue source,
    /// skipped when SullyGnome or a full StreamsCharts listing answered.
    pub twitchtracker_attempted: bool,
    /// Whether StreamsCharts contributed only its recent overview table
    /// and no other source produced streams.
    pub streamscharts_overview_only: bool,
    /// Whether any source stopped at its page cap before its cutoff.
    pub truncated_by_page_limit: bool,
    /// Per-source failures, each prefixed with the source name. Sources
    /// that answered (even empty) add no entry.
    pub source_errors: Vec<String>,
}

/// Merge two tracker histories, deduped by broadcast ID.
///
/// The primary list wins duplicates (its timestamps are authoritative for
/// the merged entry); the result is newest first.
///
/// # Arguments
///
/// * `primary` - Preferred streams (already deduped).
/// * `secondary` - Streams merged in behind the primary ones.
///
/// # Returns
///
/// Deduped streams sorted by start timestamp descending.
///
/// # Examples
///
/// ```
/// use tbf_new::twitch::tracker::{StartPrecision, TrackerStream, merge_streams};
///
/// let primary = vec![TrackerStream { id: 11, label: "a".to_string(), base_timestamp: 300, precision: StartPrecision::Exact }];
/// let secondary = vec![
///     TrackerStream { id: 11, label: "b".to_string(), base_timestamp: 300, precision: StartPrecision::Exact },
///     TrackerStream { id: 22, label: "c".to_string(), base_timestamp: 400, precision: StartPrecision::Exact },
/// ];
/// let merged = merge_streams(&primary, &secondary);
/// assert_eq!(merged.len(), 2);
/// assert_eq!(merged[0].id, 22);
/// assert_eq!(merged[1].label, "a");
/// ```
pub fn merge_streams(primary: &[TrackerStream], secondary: &[TrackerStream]) -> Vec<TrackerStream> {
    let mut merged: Vec<TrackerStream> = Vec::with_capacity(primary.len() + secondary.len());
    for stream in primary.iter().chain(secondary) {
        if !merged.iter().any(|known| known.id == stream.id) {
            merged.push(stream.clone());
        }
    }
    merged.sort_by(|left, right| {
        right
            .base_timestamp
            .cmp(&left.base_timestamp)
            .then_with(|| right.id.cmp(&left.id))
    });
    merged
}

/// Fetch a channel's hidden-stream history from every tracker source.
///
/// SullyGnome is the primary full-history source. StreamsCharts always
/// contributes: only its recent overview table when SullyGnome already
/// produced a history (the overview separates reconnect-split segments
/// SullyGnome combines), otherwise its full paged history with the
/// overview as fallback. TwitchTracker is a rescue source: attempted on
/// its first listing page only when neither of the others produced a
/// full history. All streams merge deduped by broadcast ID. Sources the
/// user disabled are skipped entirely and record no error.
///
/// # Arguments
///
/// * `client` - Shared HTTP client.
/// * `bases` - Site roots and source selection, so tests can point at
///   loopback servers.
/// * `username` - Channel login name (already lowercased).
/// * `since` - Earliest start timestamp to keep.
/// * `cookies` - StreamsCharts cookie header value, if configured.
///
/// # Returns
///
/// Merged history with per-source counts and failures.
///
/// # Errors
///
/// Returns an error only when every enabled source failed; partially
/// available history still succeeds with the failures recorded in
/// [`HiddenHistory::source_errors`].
pub async fn fetch_hidden_history_from(
    client: &Client,
    bases: &TrackerBases<'_>,
    username: &str,
    since: i64,
    cookies: Option<&str>,
) -> Result<HiddenHistory> {
    let mut merged: Vec<TrackerStream> = Vec::new();
    let mut source_errors: Vec<String> = Vec::new();
    let mut truncated = false;

    let mut sully_count = 0_usize;
    let mut sully_ok = false;
    if TrackerSource::Sullygnome.enabled(bases.sources) {
        match sully::fetch_history_from(client, bases.sully, username, since).await {
            Ok(history) => {
                sully_ok = true;
                sully_count = history.streams.len();
                truncated |= history.truncated_by_page_limit;
                merged = merge_streams(&merged, &history.streams);
            }
            Err(error) => source_errors.push(format!("SullyGnome history unavailable: {error:#}")),
        }
    }

    let mut streamscharts_count = 0_usize;
    let mut streamscharts_overview_only = false;
    let mut streamscharts_ok = false;
    if !TrackerSource::Streamscharts.enabled(bases.sources) {
        // Disabled by the user: contribute nothing, record nothing.
    } else if sully_count > 0 {
        match fetch_channel_streams_from(client, bases.streamscharts, username, cookies).await {
            Ok(recent) => {
                streamscharts_ok = true;
                streamscharts_overview_only = true;
                let recent: Vec<TrackerStream> = recent
                    .into_iter()
                    .filter(|stream| stream.base_timestamp >= since)
                    .collect();
                streamscharts_count = recent.len();
                merged = merge_streams(&merged, &recent);
            }
            Err(error) => {
                source_errors.push(format!("StreamsCharts overview unavailable: {error:#}"))
            }
        }
    } else {
        match fetch_channel_history_from(client, bases.streamscharts, username, since, cookies)
            .await
        {
            Ok(history) => {
                streamscharts_ok = true;
                streamscharts_overview_only = history.overview_fallback;
                streamscharts_count = history.streams.len();
                truncated |= history.truncated_by_page_limit;
                merged = merge_streams(&merged, &history.streams);
            }
            Err(error) => {
                source_errors.push(format!("StreamsCharts history unavailable: {error:#}"))
            }
        }
    }

    let mut twitchtracker_count = 0_usize;
    let mut twitchtracker_ok = false;
    // TwitchTracker sits behind bot protection and usually only repeats
    // recent streams, so it is a rescue source: skip it entirely when
    // SullyGnome produced a history or the full StreamsCharts listing
    // answered. Attempt it when nothing full answered (empty merge or
    // StreamsCharts fell back to its overview).
    let twitchtracker_attempted = TrackerSource::Twitchtracker.enabled(bases.sources)
        && sully_count == 0
        && (merged.is_empty() || streamscharts_overview_only);
    if twitchtracker_attempted {
        match twitchtracker::fetch_recent_streams_from(client, bases.twitchtracker, username, since)
            .await
        {
            Ok(streams) => {
                twitchtracker_ok = true;
                twitchtracker_count = streams.len();
                merged = merge_streams(&merged, &streams);
            }
            Err(error) => {
                source_errors.push(format!("TwitchTracker history unavailable: {error:#}"))
            }
        }
    }

    if !sully_ok && !streamscharts_ok && !twitchtracker_ok {
        anyhow::bail!("{}", source_errors.join("; "));
    }
    Ok(HiddenHistory {
        streams: merged,
        sully_count,
        streamscharts_count,
        twitchtracker_count,
        twitchtracker_attempted,
        streamscharts_overview_only: streamscharts_overview_only
            && sully_count == 0
            && twitchtracker_count == 0,
        truncated_by_page_limit: truncated,
        source_errors,
    })
}

/// Fetch a channel's merged tracker history from the public sites.
///
/// See [`fetch_hidden_history_from`] for the merge and error contract.
///
/// # Arguments
///
/// * `client` - Shared HTTP client.
/// * `username` - Channel login name (already lowercased).
/// * `since` - Earliest start timestamp to keep.
/// * `cookies` - StreamsCharts cookie header value, if configured.
/// * `sources` - Enabled tracker sources; empty means all three.
///
/// # Returns
///
/// Merged history with per-source counts and failures.
///
/// # Errors
///
/// Returns an error only when every enabled source failed.
pub async fn fetch_hidden_history(
    client: &Client,
    username: &str,
    since: i64,
    cookies: Option<&str>,
    sources: &[TrackerSource],
) -> Result<HiddenHistory> {
    let bases = TrackerBases {
        sully: "https://sullygnome.com",
        streamscharts: "https://streamscharts.com",
        twitchtracker: "https://twitchtracker.com",
        sources,
    };
    fetch_hidden_history_from(client, &bases, username, since, cookies).await
}

#[cfg(test)]
mod tests {
    use super::*;

    const CHANNEL_FIXTURE: &str = concat!(
        r#"<button data-custom-href="https://streamscharts.com/channels/spinahalina/streams/318810661733"></button>"#,
        r#"<button data-custom-href="https://streamscharts.com/channels/spinahalina/streams/318810661733"></button>"#,
        r#"<span title="03 Oct, 16:35">03 Oct, 16:35</span>"#,
        r#"<button data-custom-href="https://streamscharts.com/channels/spinahalina/streams/317016222164"></button>"#,
        r#"<span title="30 Sep, 16:35">30 Sep, 16:35</span>"#,
        r#"<span title="Growth of stuff">x</span>"#,
        r#"<a href="https://streamscharts.com/channels/spinahalina/streams">All streams</a>"#,
    );

    #[test]
    fn ids_dedupe_and_keep_order() {
        assert_eq!(
            extract_stream_ids(CHANNEL_FIXTURE),
            [318810661733, 317016222164]
        );
    }

    #[test]
    fn labels_skip_tooltips() {
        assert_eq!(
            extract_stream_labels(CHANNEL_FIXTURE),
            ["03 Oct, 16:35", "30 Sep, 16:35"]
        );
    }

    #[test]
    fn streams_pair_ids_with_labels() {
        let streams = parse_channel_streams(CHANNEL_FIXTURE, 1791139200);
        assert_eq!(streams.len(), 2);
        assert_eq!(streams[0].id, 318810661733);
        assert_eq!(streams[0].label, "03 Oct, 16:35");
        assert_eq!(streams[0].base_timestamp, 1791045300);
        assert_eq!(streams[0].precision, StartPrecision::MinuteLabel);
        assert_eq!(streams[1].id, 317016222164);
    }

    #[test]
    fn tracker_time_parses_utc() {
        assert_eq!(
            parse_tracker_time("03 Oct, 16:35", 1791139200),
            Some(1791045300)
        );
    }

    #[test]
    fn tracker_time_rejects_garbage() {
        assert_eq!(parse_tracker_time("Growth of stuff", 1791139200), None);
        assert_eq!(parse_tracker_time("", 1791139200), None);
        assert_eq!(parse_tracker_time("03 Oct 16:35", 1791139200), None);
    }

    #[test]
    fn tracker_time_accepts_unpadded_days() {
        assert_eq!(
            parse_tracker_time("3 Oct, 16:35", 1791139200),
            Some(1791045300)
        );
    }

    #[test]
    fn tracker_time_rejects_impossible_dates() {
        assert_eq!(parse_tracker_time("32 Oct, 10:00", 1791139200), None);
        assert_eq!(parse_tracker_time("31 Feb, 10:00", 1791139200), None);
        assert_eq!(parse_tracker_time("03 Oct, 25:00", 1791139200), None);
        assert_eq!(parse_tracker_time("03 Foo, 10:00", 1791139200), None);
        assert_eq!(parse_tracker_time("03 Oct, 16:35:00", 1791139200), None);
    }

    #[test]
    fn labels_read_single_quoted_attributes() {
        let html = r#"<span title='03 Oct, 16:35'>x</span><span title='Growth of stuff'>y</span>"#;
        assert_eq!(extract_stream_labels(html), ["03 Oct, 16:35"]);
    }

    #[test]
    fn tracker_time_rolls_back_future_december() {
        // 2026-01-02 UTC; a December label belongs to 2025.
        let now = 1767312000;
        let parsed = parse_tracker_time("30 Dec, 16:35", now).expect("parses");
        assert!(parsed < now);
        assert_eq!(
            chrono::DateTime::from_timestamp(parsed, 0)
                .expect("in range")
                .format("%Y-%m-%d")
                .to_string(),
            "2025-12-30"
        );
    }

    #[test]
    fn channel_url_trims_slash() {
        assert_eq!(
            channel_url("https://streamscharts.com/", "spinahalina"),
            "https://streamscharts.com/channels/spinahalina"
        );
    }

    #[tokio::test]
    async fn fetch_reads_loopback_channel_page() {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let addr = listener.local_addr().expect("read local addr");
        std::thread::spawn(move || {
            let Ok((mut stream, _)) = listener.accept() else {
                return;
            };
            let mut request = [0_u8; 2048];
            let _ = stream.read(&mut request);
            let body = CHANNEL_FIXTURE;
            let _ = write!(
                stream,
                "HTTP/1.1 200 OK\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
        });
        let client = Client::new();
        let streams =
            fetch_channel_streams_from(&client, &format!("http://{addr}"), "spinahalina", None)
                .await
                .expect("loopback fetch works");
        assert!(!streams.is_empty());
        assert_eq!(streams[0].id, 318810661733);
    }

    #[tokio::test]
    async fn fetch_missing_channel_yields_empty() {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let addr = listener.local_addr().expect("read local addr");
        std::thread::spawn(move || {
            let Ok((mut stream, _)) = listener.accept() else {
                return;
            };
            let mut request = [0_u8; 1024];
            let _ = stream.read(&mut request);
            let _ = write!(
                stream,
                "HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
            );
        });
        let client = Client::new();
        let streams =
            fetch_channel_streams_from(&client, &format!("http://{addr}"), "nosuchchannel", None)
                .await
                .expect("404 is empty");
        assert!(streams.is_empty());
    }

    /// Serve one 200 reply while recording whether a `Cookie` header arrived.
    fn serve_cookie_probe(seen: std::sync::Arc<std::sync::atomic::AtomicBool>) -> String {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let addr = listener.local_addr().expect("read local addr");
        std::thread::spawn(move || {
            let Ok((mut stream, _)) = listener.accept() else {
                return;
            };
            let mut request = [0_u8; 2048];
            let _ = stream.read(&mut request);
            let head = String::from_utf8_lossy(&request).to_lowercase();
            if head.contains("\r\ncookie: cf_clearance=test-cookie") {
                seen.store(true, std::sync::atomic::Ordering::SeqCst);
            }
            let _ = write!(
                stream,
                "HTTP/1.1 200 OK\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
            );
        });
        format!("http://{addr}")
    }

    #[tokio::test]
    async fn cookies_are_sent_when_configured() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};

        let seen = Arc::new(AtomicBool::new(false));
        let base = serve_cookie_probe(seen.clone());
        let client = Client::new();
        fetch_channel_streams_from(&client, &base, "u", Some("cf_clearance=test-cookie"))
            .await
            .expect("cookie fetch works");
        assert!(seen.load(Ordering::SeqCst), "Cookie header arrived");
    }

    #[tokio::test]
    async fn no_cookie_header_by_default() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};

        let seen = Arc::new(AtomicBool::new(false));
        let base = serve_cookie_probe(seen.clone());
        let client = Client::new();
        fetch_channel_streams_from(&client, &base, "u", None)
            .await
            .expect("plain fetch works");
        assert!(!seen.load(Ordering::SeqCst), "no Cookie header sent");
    }

    fn day_start(year: i32, month: u32, day: u32) -> i64 {
        chrono::NaiveDate::from_ymd_opt(year, month, day)
            .expect("valid date")
            .and_hms_opt(0, 0, 0)
            .expect("midnight exists")
            .and_utc()
            .timestamp()
    }

    fn date_of(timestamp: i64) -> String {
        chrono::DateTime::from_timestamp(timestamp, 0)
            .expect("in range")
            .format("%Y-%m-%d")
            .to_string()
    }

    #[test]
    fn history_cutoff_spans_three_calendar_months() {
        assert_eq!(
            date_of(history_cutoff(day_start(2026, 10, 4))),
            "2026-07-04"
        );
        assert_eq!(
            date_of(history_cutoff(day_start(2026, 1, 15))),
            "2025-10-15"
        );
    }

    #[test]
    fn history_cutoff_months_spans_requested_months() {
        let now = day_start(2026, 10, 4);
        assert_eq!(date_of(history_cutoff_months(now, 1)), "2026-09-04");
        assert_eq!(date_of(history_cutoff_months(now, 6)), "2026-04-04");
        assert_eq!(date_of(history_cutoff_months(now, 12)), "2025-10-04");
        assert_eq!(history_cutoff_months(now, 3), history_cutoff(now));
        assert_eq!(history_cutoff_months(now, 0), now);
    }

    #[test]
    fn history_page_urls_paginate() {
        assert_eq!(
            history_page_url("https://streamscharts.com/", "spinahalina", 1),
            "https://streamscharts.com/channels/spinahalina/streams"
        );
        assert_eq!(
            history_page_url("https://streamscharts.com", "spinahalina", 3),
            "https://streamscharts.com/channels/spinahalina/streams?page=3"
        );
    }

    /// Serve canned bodies routed by request path from a background thread.
    fn serve_routed(routes: Vec<(&'static str, &'static str, u16)>) -> String {
        use std::io::{Read, Write};
        use std::net::TcpListener;
        use std::sync::Arc;

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let addr = listener.local_addr().expect("read local addr");
        let routes = Arc::new(routes);
        std::thread::spawn(move || {
            for _ in 0..16 {
                let Ok((mut stream, _)) = listener.accept() else {
                    break;
                };
                let routes = routes.clone();
                std::thread::spawn(move || {
                    let mut request = [0_u8; 2048];
                    let _ = stream.read(&mut request);
                    let head = String::from_utf8_lossy(&request);
                    let path = head.split_whitespace().nth(1).unwrap_or_default();
                    let (body, status) = routes
                        .iter()
                        .find(|(prefix, _, _)| path.contains(prefix))
                        .map(|(_, body, status)| (*body, *status))
                        .unwrap_or(("", 404));
                    let reason = match status {
                        200 => "OK",
                        403 => "Forbidden",
                        _ => "Not Found",
                    };
                    let _ = write!(
                        stream,
                        "HTTP/1.1 {status} {reason}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                        body.len()
                    );
                });
            }
        });
        format!("http://{addr}")
    }

    #[test]
    fn streams_pair_positionally_not_by_index() {
        // A date-shaped header tooltip must not shift every row's pairing:
        // each ID takes the first label after it.
        let html = concat!(
            r#"<span title="01 Oct, 10:00">header</span>"#,
            r#"<button data-custom-href="https://streamscharts.com/channels/u/streams/11"></button>"#,
            r#"<button data-custom-href="https://streamscharts.com/channels/u/streams/11"></button>"#,
            r#"<span title="03 Oct, 16:35">03 Oct, 16:35</span>"#,
            r#"<button data-custom-href="https://streamscharts.com/channels/u/streams/22"></button>"#,
            r#"<span title="30 Sep, 16:35">30 Sep, 16:35</span>"#,
        );
        let streams = parse_channel_streams(html, 1791139200);
        assert_eq!(streams.len(), 2);
        assert_eq!(streams[0].id, 11);
        assert_eq!(streams[0].label, "03 Oct, 16:35");
        assert_eq!(streams[1].id, 22);
        assert_eq!(streams[1].label, "30 Sep, 16:35");
    }

    #[test]
    fn streams_pair_explicit_year_labels() {
        let html = concat!(
            r#"<button data-custom-href="https://streamscharts.com/channels/u/streams/44"></button>"#,
            r#"<span title="21 Sep 2026, 16:21">21 Sep 2026, 16:21</span>"#,
        );
        let streams = parse_channel_streams(html, 1791139200);
        assert_eq!(streams.len(), 1);
        assert_eq!(streams[0].id, 44);
        assert_eq!(streams[0].base_timestamp, 1790007660);
    }

    #[test]
    fn stream_without_label_does_not_steal_next_label() {
        // Row 11 has no airtime of its own: it is skipped instead of taking
        // row 22's label, and 22 still pairs correctly.
        let html = concat!(
            r#"<button data-custom-href="https://streamscharts.com/channels/u/streams/11"></button>"#,
            r#"<button data-custom-href="https://streamscharts.com/channels/u/streams/22"></button>"#,
            r#"<span title="03 Oct, 16:35">03 Oct, 16:35</span>"#,
        );
        let streams = parse_channel_streams(html, 1791139200);
        assert_eq!(streams.len(), 1);
        assert_eq!(streams[0].id, 22);
        assert_eq!(streams[0].label, "03 Oct, 16:35");
    }

    #[test]
    fn tracker_time_parses_explicit_year() {
        assert_eq!(
            parse_tracker_time("21 Sep 2026, 16:21", 1791139200),
            Some(1790007660)
        );
        assert_eq!(parse_tracker_time("21 Sep 202, 16:21", 1791139200), None);
    }

    #[tokio::test]
    async fn history_walks_pages_until_cutoff() {
        let now = chrono::Utc::now();
        let now_ts = now.timestamp();
        let recent = now.format("%d %b, %H:%M").to_string();
        let old = (now - chrono::Duration::days(100))
            .format("%d %b, %H:%M")
            .to_string();
        let page1 = format!(
            r#"<button data-custom-href="https://streamscharts.com/channels/u/streams/111"></button><span title="{recent}">{recent}</span><button data-custom-href="https://streamscharts.com/channels/u/streams/222"></button><span title="{recent}">{recent}</span>"#
        );
        let page2 = format!(
            r#"<button data-custom-href="https://streamscharts.com/channels/u/streams/333"></button><span title="{old}">{old}</span>"#
        );
        // The router needs `'static` bodies, so leak the built fixtures.
        let page1: &'static str = Box::leak(page1.into_boxed_str());
        let page2: &'static str = Box::leak(page2.into_boxed_str());
        let base = serve_routed(vec![("page=2", page2, 200), ("/streams", page1, 200)]);
        let client = Client::new();
        let since = history_cutoff(now_ts);
        let history = fetch_channel_history_from(&client, &base, "u", since, None)
            .await
            .expect("history walks");
        assert_eq!(
            history
                .streams
                .iter()
                .map(|stream| stream.id)
                .collect::<Vec<_>>(),
            [111, 222]
        );
        assert_eq!(history.pages_walked, 2);
        assert!(!history.overview_fallback);
        assert!(!history.truncated_by_page_limit);
    }

    #[tokio::test]
    async fn history_falls_back_to_overview_when_listing_blocked() {
        let base = serve_routed(vec![
            ("/streams", "", 403),
            ("/channels/u", CHANNEL_FIXTURE, 200),
        ]);
        let client = Client::new();
        // A cutoff far in the past keeps every overview row.
        let history = fetch_channel_history_from(&client, &base, "u", 0, None)
            .await
            .expect("overview fallback works");
        assert_eq!(
            history
                .streams
                .iter()
                .map(|stream| stream.id)
                .collect::<Vec<_>>(),
            [318810661733, 317016222164]
        );
        assert!(history.overview_fallback);
    }

    #[tokio::test]
    async fn history_falls_back_to_overview_when_listing_empty() {
        let base = serve_routed(vec![
            ("/channels/u/streams", "", 200),
            ("/channels/u", CHANNEL_FIXTURE, 200),
        ]);
        let client = Client::new();
        let history = fetch_channel_history_from(&client, &base, "u", 0, None)
            .await
            .expect("empty listing falls back");
        assert_eq!(history.streams.len(), 2);
        assert!(history.overview_fallback);
    }

    #[tokio::test]
    async fn history_missing_channel_yields_empty() {
        let base = serve_routed(vec![]);
        let client = Client::new();
        let history = fetch_channel_history_from(&client, &base, "nosuchchannel", 0, None)
            .await
            .expect("404 history is empty");
        assert!(history.streams.is_empty());
        assert!(!history.overview_fallback);
    }

    #[tokio::test]
    async fn history_flags_page_limit_truncation() {
        // One fresh in-cutoff stream per page across all twelve pages: the
        // walk exhausts the page cap without ever reaching the cutoff.
        let now = chrono::Utc::now();
        let recent = now.format("%d %b, %H:%M").to_string();
        let mut bodies: Vec<&'static str> = Vec::new();
        let mut prefixes: Vec<&'static str> = Vec::new();
        for page in 1..=12_usize {
            let id = 1000 + page as u64;
            let body = format!(
                r#"<button data-custom-href="https://streamscharts.com/channels/u/streams/{id}"></button><span title="{recent}">{recent}</span>"#
            );
            bodies.push(Box::leak(body.into_boxed_str()));
            if page > 1 {
                let prefix = format!("page={page}");
                prefixes.push(Box::leak(prefix.into_boxed_str()));
            }
        }
        let mut routes: Vec<(&'static str, &'static str, u16)> = prefixes
            .into_iter()
            .zip(bodies.iter().skip(1))
            .map(|(prefix, body)| (prefix, *body, 200))
            .collect();
        routes.push(("/channels/u/streams", bodies[0], 200));
        let base = serve_routed(routes);
        let client = Client::new();
        let history =
            fetch_channel_history_from(&client, &base, "u", history_cutoff(now.timestamp()), None)
                .await
                .expect("paged history walks");
        assert_eq!(history.streams.len(), 12);
        assert_eq!(history.pages_walked, 12);
        assert!(history.truncated_by_page_limit);
    }

    #[test]
    fn merge_dedupes_primary_wins_and_sorts_newest_first() {
        let primary = vec![
            TrackerStream {
                id: 11,
                label: "primary".to_string(),
                base_timestamp: 100,
                precision: StartPrecision::Exact,
            },
            TrackerStream {
                id: 22,
                label: "p22".to_string(),
                base_timestamp: 300,
                precision: StartPrecision::Exact,
            },
        ];
        let secondary = vec![
            TrackerStream {
                id: 11,
                label: "secondary".to_string(),
                base_timestamp: 100,
                precision: StartPrecision::MinuteLabel,
            },
            TrackerStream {
                id: 33,
                label: "s33".to_string(),
                base_timestamp: 200,
                precision: StartPrecision::MinuteLabel,
            },
        ];
        let merged = merge_streams(&primary, &secondary);
        assert_eq!(
            merged.iter().map(|stream| stream.id).collect::<Vec<_>>(),
            [22, 33, 11]
        );
        assert_eq!(merged[2].label, "primary");
    }

    #[tokio::test]
    async fn hidden_history_merges_all_sources() {
        let sully_base = serve_routed(vec![
            (
                "channeltables",
                r#"{"recordsTotal":2,"data":[{"streamId":901,"startDateTime":"2026-12-09T12:00:00Z"},{"streamId":902,"startDateTime":"2026-12-08T12:00:00Z"}]}"#,
                200,
            ),
            (
                "/channel/u",
                "SullyJS.Tables.CreateChannelStreams('channelStreams', '90', 1, 'desc', '12345', '');",
                200,
            ),
        ]);
        let streamscharts_base = serve_routed(vec![
            ("/streams", "", 403),
            ("/channels/u", CHANNEL_FIXTURE, 200),
        ]);
        let twitchtracker_base = serve_routed(vec![]);
        let bases = TrackerBases {
            sully: &sully_base,
            streamscharts: &streamscharts_base,
            twitchtracker: &twitchtracker_base,
            sources: &[],
        };
        let client = Client::new();
        let history = fetch_hidden_history_from(&client, &bases, "u", 0, None)
            .await
            .expect("merged history works");
        assert_eq!(history.sully_count, 2);
        assert_eq!(history.streamscharts_count, 2);
        assert_eq!(history.twitchtracker_count, 0);
        assert!(!history.twitchtracker_attempted);
        assert!(!history.streamscharts_overview_only);
        assert!(history.source_errors.is_empty());
        assert_eq!(
            history
                .streams
                .iter()
                .map(|stream| stream.id)
                .collect::<Vec<_>>(),
            [901, 902, 318810661733, 317016222164]
        );
    }

    #[tokio::test]
    async fn hidden_history_falls_back_when_sully_empty() {
        let sully_base = serve_routed(vec![]);
        let streamscharts_base = serve_routed(vec![
            ("/streams", "", 403),
            ("/channels/u", CHANNEL_FIXTURE, 200),
        ]);
        let twitchtracker_base = serve_routed(vec![]);
        let bases = TrackerBases {
            sully: &sully_base,
            streamscharts: &streamscharts_base,
            twitchtracker: &twitchtracker_base,
            sources: &[],
        };
        let client = Client::new();
        let history = fetch_hidden_history_from(&client, &bases, "u", 0, None)
            .await
            .expect("fallback history works");
        assert_eq!(history.sully_count, 0);
        assert_eq!(history.streams.len(), 2);
        assert!(history.streamscharts_overview_only);
    }

    #[tokio::test]
    async fn hidden_history_twitchtracker_rescues_overview_only() {
        let sully_base = serve_routed(vec![]);
        let streamscharts_base = serve_routed(vec![
            ("/streams", "", 403),
            ("/channels/u", CHANNEL_FIXTURE, 200),
        ]);
        let twitchtracker_base = serve_routed(vec![(
            "/streams",
            r#"<a href="/u/streams/777">s</a><span>2026-12-01 00:00:00</span>"#,
            200,
        )]);
        let bases = TrackerBases {
            sully: &sully_base,
            streamscharts: &streamscharts_base,
            twitchtracker: &twitchtracker_base,
            sources: &[],
        };
        let client = Client::new();
        let history = fetch_hidden_history_from(&client, &bases, "u", 0, None)
            .await
            .expect("rescue history works");
        assert!(history.twitchtracker_attempted);
        assert_eq!(history.twitchtracker_count, 1);
        assert!(!history.streamscharts_overview_only);
        assert!(history.streams.iter().any(|stream| stream.id == 777));
    }

    #[tokio::test]
    async fn hidden_history_errors_when_every_source_fails() {
        let sully_base = serve_routed(vec![("/", "", 403)]);
        let streamscharts_base = serve_routed(vec![("/", "", 403)]);
        let twitchtracker_base = serve_routed(vec![("/", "", 403)]);
        let bases = TrackerBases {
            sully: &sully_base,
            streamscharts: &streamscharts_base,
            twitchtracker: &twitchtracker_base,
            sources: &[],
        };
        let client = Client::new();
        let error = fetch_hidden_history_from(&client, &bases, "u", 0, None)
            .await
            .expect_err("all sources down is an error");
        let message = format!("{error:#}");
        assert!(message.contains("SullyGnome"), "names sources: {message}");
        assert!(
            message.contains("TwitchTracker"),
            "names sources: {message}"
        );
    }

    #[test]
    fn tracker_source_empty_selection_enables_all() {
        assert!(TrackerSource::Sullygnome.enabled(&[]));
        assert!(TrackerSource::Streamscharts.enabled(&[]));
        assert!(TrackerSource::Twitchtracker.enabled(&[]));
        let only_sully = [TrackerSource::Sullygnome];
        assert!(TrackerSource::Sullygnome.enabled(&only_sully));
        assert!(!TrackerSource::Streamscharts.enabled(&only_sully));
    }

    #[tokio::test]
    async fn hidden_history_honors_source_selection() {
        // SullyGnome would succeed, but only StreamsCharts is selected:
        // its listing is guarded, so the overview fallback answers.
        let sully_base = serve_routed(vec![
            (
                "channeltables",
                r#"{"recordsTotal":1,"data":[{"streamId":901,"startDateTime":"2026-12-09T12:00:00Z"}]}"#,
                200,
            ),
            (
                "/channel/u",
                "SullyJS.Tables.CreateChannelStreams('channelStreams', '90', 1, 'desc', '12345', '');",
                200,
            ),
        ]);
        let streamscharts_base = serve_routed(vec![
            ("/streams", "", 403),
            ("/channels/u", CHANNEL_FIXTURE, 200),
        ]);
        let twitchtracker_base = serve_routed(vec![("/", "", 403)]);
        let bases = TrackerBases {
            sully: &sully_base,
            streamscharts: &streamscharts_base,
            twitchtracker: &twitchtracker_base,
            sources: &[TrackerSource::Streamscharts],
        };
        let client = Client::new();
        let history = fetch_hidden_history_from(&client, &bases, "u", 0, None)
            .await
            .expect("selected source history works");
        assert_eq!(history.sully_count, 0);
        assert!(!history.twitchtracker_attempted);
        assert_eq!(history.streams.len(), 2);
        assert!(history.streamscharts_overview_only);
        assert!(history.source_errors.is_empty());
    }

    #[tokio::test]
    async fn hidden_history_sully_only_skips_streamscharts() {
        let sully_base = serve_routed(vec![
            (
                "channeltables",
                r#"{"recordsTotal":1,"data":[{"streamId":901,"startDateTime":"2026-12-09T12:00:00Z"}]}"#,
                200,
            ),
            (
                "/channel/u",
                "SullyJS.Tables.CreateChannelStreams('channelStreams', '90', 1, 'desc', '12345', '');",
                200,
            ),
        ]);
        let streamscharts_base = serve_routed(vec![("/", "", 403)]);
        let twitchtracker_base = serve_routed(vec![("/", "", 403)]);
        let bases = TrackerBases {
            sully: &sully_base,
            streamscharts: &streamscharts_base,
            twitchtracker: &twitchtracker_base,
            sources: &[TrackerSource::Sullygnome],
        };
        let client = Client::new();
        let history = fetch_hidden_history_from(&client, &bases, "u", 0, None)
            .await
            .expect("sully-only history works");
        assert_eq!(history.sully_count, 1);
        assert_eq!(history.streamscharts_count, 0);
        assert_eq!(history.streams.len(), 1);
        assert!(history.source_errors.is_empty());
    }
}
