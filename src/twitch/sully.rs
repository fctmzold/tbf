use anyhow::{Context, Result};
use reqwest::Client;

use crate::twitch::retry::{Failure, check_http_status, classify_request, with_retry};
use crate::twitch::tracker::TrackerStream;
use crate::util::format_utc;

/// Rows requested per SullyGnome API page.
const PAGE_LENGTH: usize = 100;

/// API pages fetched in one run before declaring the history truncated.
///
/// At [`PAGE_LENGTH`] rows per page this covers far more streams than any
/// real schedule produces inside the widest preset range.
const MAX_PAGES: usize = 12;

/// Preset lookback ranges SullyGnome offers, ascending.
const RANGE_PRESETS: [i64; 3] = [90, 180, 365];

/// One channel's SullyGnome stream history.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SullyHistory {
    /// Streams at or after the cutoff, newest first, deduped by ID.
    pub streams: Vec<TrackerStream>,
    /// Whether the page cap stopped the walk before the API was exhausted,
    /// so older history may exist beyond what was read.
    pub truncated_by_page_limit: bool,
}

/// Extract the numeric SullyGnome channel ID from a channel streams page.
///
/// The page embeds a `CreateChannelStreams(container, range, page, order,
/// '<id>', lang)` call; the fifth argument is the Twitch user ID the table
/// API is keyed by.
///
/// # Arguments
///
/// * `html` - Channel streams page HTML.
///
/// # Returns
///
/// The numeric channel ID, or `None` when the call is absent or malformed.
///
/// # Examples
///
/// ```
/// use tbf_new::twitch::sully::parse_channel_id;
///
/// let html = "SullyJS.Tables.CreateChannelStreams('channelStreams', '90', 1, 'desc', '40478195', '');";
/// assert_eq!(parse_channel_id(html), Some(40478195));
/// assert_eq!(parse_channel_id("<html></html>"), None);
/// ```
pub fn parse_channel_id(html: &str) -> Option<u64> {
    let rest = html.split("CreateChannelStreams(").nth(1)?;
    let args = rest.split(')').next()?;
    // Arguments: container, range, page, order, channel id, language.
    let raw = args.split(',').nth(4)?;
    raw.trim()
        .trim_matches(|c| c == '\'' || c == '"' || c == ' ')
        .parse()
        .ok()
}

/// Smallest SullyGnome preset range covering `days_needed` days.
///
/// # Arguments
///
/// * `days_needed` - Lookback required by the caller's cutoff.
///
/// # Returns
///
/// One of 90, 180, or 365; 365 when more than a year is needed.
fn range_preset(days_needed: i64) -> i64 {
    RANGE_PRESETS
        .into_iter()
        .find(|preset| *preset >= days_needed)
        .unwrap_or(*RANGE_PRESETS.last().expect("preset list is non-empty"))
}

/// One parsed SullyGnome table page.
struct StreamsPage {
    /// Total matching rows across all pages (`recordsTotal`).
    total: u64,
    /// Rows at or after the cutoff, in page order.
    streams: Vec<TrackerStream>,
}

/// Parse one SullyGnome streams table response.
///
/// Rows carry the Twitch broadcast ID (`streamId`, numeric or string) and
/// an RFC3339 UTC start (`startDateTime`). Rows missing either, or starting
/// before `since`, are skipped; duplicate IDs keep the first occurrence.
///
/// # Arguments
///
/// * `body` - Raw JSON response body.
/// * `since` - Earliest start timestamp to keep.
///
/// # Returns
///
/// Parsed page, or `None` when the body is not a SullyGnome table response.
///
/// # Examples
///
/// ```
/// use tbf_new::twitch::sully::parse_streams_json;
///
/// let body = r#"{"recordsTotal":2,"data":[
///     {"streamId":111,"startDateTime":"2026-01-03T00:00:00Z"},
///     {"streamId":222,"startDateTime":"2026-01-02T00:00:00Z"},
///     {"streamId":333,"startDateTime":"2025-12-31T00:00:00Z"}
/// ]}"#;
/// let streams = parse_streams_json(body, 1767225600);
/// assert_eq!(streams.len(), 2);
/// assert_eq!(streams[0].id, 111);
/// assert_eq!(streams[0].base_timestamp, 1767398400);
/// ```
pub fn parse_streams_json(body: &str, since: i64) -> Vec<TrackerStream> {
    parse_page(body, since)
        .map(|page| page.streams)
        .unwrap_or_default()
}

/// Parse one SullyGnome table response with its total row count.
fn parse_page(body: &str, since: i64) -> Option<StreamsPage> {
    let value: serde_json::Value = serde_json::from_str(body).ok()?;
    let total = value.get("recordsTotal")?.as_u64().unwrap_or(0);
    let rows = value.get("data")?.as_array()?;
    let mut streams: Vec<TrackerStream> = Vec::new();
    for row in rows {
        let id = row.get("streamId").and_then(|id| {
            id.as_u64()
                .or_else(|| id.as_str().and_then(|text| text.parse().ok()))
        });
        let base_timestamp = row
            .get("startDateTime")
            .and_then(|start| start.as_str())
            .and_then(|start| chrono::DateTime::parse_from_rfc3339(start).ok())
            .map(|moment| moment.timestamp());
        let (Some(id), Some(base_timestamp)) = (id, base_timestamp) else {
            continue;
        };
        if base_timestamp < since || streams.iter().any(|stream| stream.id == id) {
            continue;
        }
        streams.push(TrackerStream {
            id,
            label: format_utc(base_timestamp),
            base_timestamp,
            precision: crate::twitch::tracker::StartPrecision::Exact,
        });
    }
    Some(StreamsPage { total, streams })
}

/// Fetch one SullyGnome page body.
///
/// A 404 (unknown channel) yields an empty body; other failures are errors.
/// Pagination stop decisions belong to the caller.
async fn fetch_page(client: &Client, url: &str, username: &str) -> Result<String> {
    with_retry(
        || async {
            let response = client.get(url).send().await.map_err(classify_request)?;
            if response.status() == reqwest::StatusCode::NOT_FOUND {
                return Ok(String::new());
            }
            check_http_status(response.status())?;
            response.text().await.map_err(|error| {
                (
                    Failure::Permanent,
                    anyhow::anyhow!("Failed to read SullyGnome page: {error}"),
                )
            })
        },
        3,
    )
    .await
    .with_context(|| format!("SullyGnome request for '{username}' failed"))
}

/// Streams table API URL for one page of a channel history.
fn streams_api_url(base_url: &str, range: i64, channel_id: u64, start: usize) -> String {
    format!(
        "{}/api/tables/channeltables/streams/{range}/{channel_id}/%20/1/1/desc/{start}/{PAGE_LENGTH}",
        base_url.trim_end_matches('/')
    )
}

/// Fetch a channel's SullyGnome stream history back to `since`.
///
/// Reads the channel page to learn the numeric channel ID, then walks the
/// streams table newest-first until the API is exhausted, a page holds only
/// pre-cutoff rows, or the page cap stops the walk. An unknown channel
/// (404 at either step) yields an empty history.
///
/// # Arguments
///
/// * `client` - Shared HTTP client.
/// * `base_url` - Site root, so tests can point at a loopback server.
/// * `username` - Channel login name (already lowercased).
/// * `since` - Earliest start timestamp to keep.
///
/// # Returns
///
/// History with streams at or after `since`, newest first.
///
/// # Errors
///
/// Returns an error when a request fails at the transport level, a non-404
/// status arrives, the channel page carries no channel ID, or the table
/// response is not JSON.
pub async fn fetch_history_from(
    client: &Client,
    base_url: &str,
    username: &str,
    since: i64,
) -> Result<SullyHistory> {
    let now = chrono::Utc::now().timestamp();
    let days_needed = now.saturating_sub(since).div_euclid(86_400).max(1);
    let range = range_preset(days_needed);
    let base = base_url.trim_end_matches('/');
    let page_url = format!("{base}/channel/{username}/{range}/streams");
    let html = fetch_page(client, &page_url, username).await?;
    if html.is_empty() {
        return Ok(SullyHistory {
            streams: Vec::new(),
            truncated_by_page_limit: false,
        });
    }
    let Some(channel_id) = parse_channel_id(&html) else {
        anyhow::bail!("SullyGnome channel page for '{username}' carried no channel ID");
    };

    let mut ordered: Vec<TrackerStream> = Vec::new();
    let mut truncated = false;
    for page in 0..MAX_PAGES {
        let start = page.saturating_mul(PAGE_LENGTH);
        let url = streams_api_url(base_url, range, channel_id, start);
        let body = fetch_page(client, &url, username).await?;
        if body.is_empty() {
            break;
        }
        let Some(parsed) = parse_page(&body, since) else {
            anyhow::bail!("SullyGnome streams response for '{username}' was not JSON");
        };
        let total = parsed.total;
        let fresh: Vec<TrackerStream> = parsed
            .streams
            .into_iter()
            .filter(|stream| !ordered.iter().any(|known| known.id == stream.id))
            .collect();
        let exhausted = (start as u64).saturating_add(PAGE_LENGTH as u64) >= total;
        let fresh_count = fresh.len();
        ordered.extend(fresh);
        if fresh_count == 0 || exhausted {
            break;
        }
        if page + 1 == MAX_PAGES {
            truncated = true;
        }
    }
    Ok(SullyHistory {
        streams: ordered,
        truncated_by_page_limit: truncated,
    })
}

/// Fetch a channel's stream history from the public SullyGnome site.
///
/// See [`fetch_history_from`] for the pagination and error contract.
///
/// # Arguments
///
/// * `client` - Shared HTTP client.
/// * `username` - Channel login name (already lowercased).
/// * `since` - Earliest start timestamp to keep.
///
/// # Returns
///
/// History with streams at or after `since`, newest first.
///
/// # Errors
///
/// Returns an error when a request fails at the transport level, a non-404
/// status arrives, the channel page carries no channel ID, or the table
/// response is not JSON.
pub async fn fetch_history(client: &Client, username: &str, since: i64) -> Result<SullyHistory> {
    fetch_history_from(client, "https://sullygnome.com", username, since).await
}

#[cfg(test)]
mod tests {
    use super::*;

    const CHANNEL_PAGE: &str = "<script>SullyJS.Tables.CreateChannelStreams('channelStreams', '90', 1, 'desc', '40478195', '');</script>";

    #[test]
    fn channel_id_reads_fifth_argument() {
        assert_eq!(parse_channel_id(CHANNEL_PAGE), Some(40478195));
        assert_eq!(parse_channel_id("<html>nothing here</html>"), None);
        assert_eq!(parse_channel_id("CreateChannelStreams('a', '90')"), None);
    }

    #[test]
    fn streams_json_filters_cutoff_and_dedupes() {
        let body = r#"{"recordsTotal":4,"data":[
            {"streamId":111,"startDateTime":"2026-01-03T00:00:00Z"},
            {"streamId":"222","startDateTime":"2026-01-02T00:00:00Z"},
            {"streamId":111,"startDateTime":"2026-01-03T00:00:00Z"},
            {"streamId":333,"startDateTime":"2025-12-31T00:00:00Z"},
            {"startDateTime":"2026-01-04T00:00:00Z"}
        ]}"#;
        let streams = parse_streams_json(body, 1767225600);
        assert_eq!(
            streams.iter().map(|stream| stream.id).collect::<Vec<_>>(),
            [111, 222]
        );
        assert_eq!(streams[1].base_timestamp, 1767312000);
        assert_eq!(
            streams[0].precision,
            crate::twitch::tracker::StartPrecision::Exact
        );
        assert!(parse_streams_json("not json", 0).is_empty());
    }

    #[test]
    fn range_preset_picks_smallest_covering_range() {
        assert_eq!(range_preset(1), 90);
        assert_eq!(range_preset(90), 90);
        assert_eq!(range_preset(91), 180);
        assert_eq!(range_preset(400), 365);
    }

    /// Serve the channel page and a paged streams table from loopback.
    ///
    /// The table handler slices three fixture rows by the trailing
    /// `{start}/{length}` path segments, like the real API.
    fn serve_sully(rows: &'static str, total: u64, page_status: u16) -> String {
        use std::io::{Read, Write};
        use std::net::TcpListener;
        use std::sync::Arc;

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let addr = listener.local_addr().expect("read local addr");
        let rows = Arc::new(rows);
        std::thread::spawn(move || {
            for _ in 0..8 {
                let Ok((mut stream, _)) = listener.accept() else {
                    break;
                };
                let rows = rows.clone();
                std::thread::spawn(move || {
                    let mut request = [0_u8; 2048];
                    let _ = stream.read(&mut request);
                    let head = String::from_utf8_lossy(&request);
                    let path = head
                        .split_whitespace()
                        .nth(1)
                        .unwrap_or_default()
                        .to_string();
                    let (body, status) = if path.contains("channeltables") {
                        let segments: Vec<&str> = path.trim_end_matches('/').split('/').collect();
                        let start: usize = segments
                            .get(segments.len().saturating_sub(2))
                            .and_then(|text| text.parse().ok())
                            .unwrap_or(0);
                        let length: usize = segments
                            .last()
                            .and_then(|text| text.parse().ok())
                            .unwrap_or(PAGE_LENGTH);
                        let all: Vec<&str> =
                            rows.split('\n').filter(|row| !row.is_empty()).collect();
                        let slice = &all[start.min(all.len())..(start + length).min(all.len())];
                        (
                            format!(
                                "{{\"recordsTotal\":{total},\"data\":[{}]}}",
                                slice.join(",")
                            ),
                            200,
                        )
                    } else if page_status == 200 {
                        (CHANNEL_PAGE.to_string(), 200)
                    } else {
                        (String::new(), page_status)
                    };
                    let reason = if status == 200 { "OK" } else { "Not Found" };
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

    const ROWS: &str = concat!(
        "{\"streamId\":111,\"startDateTime\":\"2026-01-03T00:00:00Z\"}\n",
        "{\"streamId\":222,\"startDateTime\":\"2026-01-02T00:00:00Z\"}\n",
        "{\"streamId\":333,\"startDateTime\":\"2026-01-01T00:00:00Z\"}",
    );

    #[tokio::test]
    async fn history_reads_channel_page_and_table() {
        let base = serve_sully(ROWS, 3, 200);
        let client = Client::new();
        let history = fetch_history_from(&client, &base, "u", 1767225600)
            .await
            .expect("loopback history works");
        assert_eq!(
            history
                .streams
                .iter()
                .map(|stream| stream.id)
                .collect::<Vec<_>>(),
            [111, 222, 333]
        );
        assert!(!history.truncated_by_page_limit);
    }

    #[tokio::test]
    async fn history_missing_channel_yields_empty() {
        let base = serve_sully(ROWS, 3, 404);
        let client = Client::new();
        let history = fetch_history_from(&client, &base, "nosuchchannel", 0)
            .await
            .expect("404 history is empty");
        assert!(history.streams.is_empty());
    }
}
