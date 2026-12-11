use anyhow::{Context, Result};
use reqwest::Client;

use crate::twitch::retry::{Failure, check_http_status, classify_request, with_retry};
use crate::twitch::tracker::TrackerStream;

/// Find `/{username}/streams/<digits>` links with their page offsets.
///
/// # Arguments
///
/// * `html` - Channel streams page HTML.
/// * `username` - Channel login name (already lowercased).
///
/// # Returns
///
/// Deduped `(offset, broadcast ID)` pairs in first-seen order.
fn stream_ids_pos(html: &str, username: &str) -> Vec<(usize, u64)> {
    let marker = format!("/{username}/streams/");
    let mut ids = Vec::new();
    for (offset, _) in html.match_indices(&marker) {
        let rest = &html[offset + marker.len()..];
        let digits: String = rest.chars().take_while(|c| c.is_numeric()).collect();
        if let Ok(id) = digits.parse::<u64>()
            && !ids.iter().any(|&(_, known): &(usize, u64)| known == id)
        {
            ids.push((offset, id));
        }
    }
    ids
}

/// Find second-precision UTC datetimes (`YYYY-MM-DD HH:MM:SS` or with `T`)
/// with their page offsets.
///
/// # Arguments
///
/// * `html` - Page HTML.
///
/// # Returns
///
/// `(offset, unix seconds)` pairs in page order, deduplicated by offset.
fn datetime_positions(html: &str) -> Vec<(usize, i64)> {
    use chrono::NaiveDateTime;

    const LEN: usize = 19;
    let bytes = html.as_bytes();
    let mut found = Vec::new();
    if bytes.len() < LEN {
        return found;
    }
    for start in 0..=bytes.len() - LEN {
        // Cheap shape prefilter before attempting a real parse.
        if bytes[start + 4] != b'-'
            || bytes[start + 7] != b'-'
            || (bytes[start + 10] != b' ' && bytes[start + 10] != b'T')
            || bytes[start + 13] != b':'
            || bytes[start + 16] != b':'
        {
            continue;
        }
        let text = &html[start..start + LEN];
        let parsed = if bytes[start + 10] == b'T' {
            NaiveDateTime::parse_from_str(text, "%Y-%m-%dT%H:%M:%S")
        } else {
            NaiveDateTime::parse_from_str(text, "%Y-%m-%d %H:%M:%S")
        };
        if let Ok(moment) = parsed {
            found.push((start, moment.and_utc().timestamp()));
        }
    }
    found
}

/// Parse a TwitchTracker channel streams page into recent streams.
///
/// Each `/{user}/streams/<broadcast-id>` link pairs with the first
/// second-precision datetime after it (rows list links before their start
/// cells), so stray datetimes elsewhere cannot misalign the pairing. Rows
/// without a later datetime, or starting before `since`, are skipped.
///
/// # Arguments
///
/// * `html` - Channel streams page HTML.
/// * `username` - Channel login name (already lowercased).
/// * `since` - Earliest start timestamp to keep.
///
/// # Returns
///
/// Streams at or after `since`, newest first as listed.
///
/// # Examples
///
/// ```
/// use tbf_new::twitch::twitchtracker::parse_channel_streams;
///
/// let html = concat!(
///     r#"<a href="/u/streams/11">stream</a><span>2026-01-03 00:00:00</span>"#,
///     r#"<a href="/u/streams/22">stream</a><span>2026-01-02 00:00:00</span>"#,
/// );
/// let streams = parse_channel_streams(html, "u", 1767225600);
/// assert_eq!(streams.len(), 2);
/// assert_eq!(streams[0].id, 11);
/// assert_eq!(streams[0].base_timestamp, 1767398400);
/// ```
pub fn parse_channel_streams(html: &str, username: &str, since: i64) -> Vec<TrackerStream> {
    let ids = stream_ids_pos(html, username);
    let mut datetimes = datetime_positions(html).into_iter().peekable();
    let mut ordered = Vec::new();
    for (index, (id_pos, id)) in ids.iter().enumerate() {
        while matches!(datetimes.peek(), Some((pos, _)) if *pos <= *id_pos) {
            datetimes.next();
        }
        let next_id_pos = ids.get(index + 1).map(|(pos, _)| *pos);
        let Some((stamp_pos, _)) = datetimes.peek() else {
            break;
        };
        if next_id_pos.is_some_and(|next| *stamp_pos >= next) {
            continue;
        }
        let (stamp_pos, timestamp) = datetimes.next().expect("peeked datetime exists");
        if timestamp >= since {
            ordered.push(TrackerStream {
                id: *id,
                label: html[stamp_pos..stamp_pos + 19].to_string(),
                base_timestamp: timestamp,
                // TwitchTracker listing times are unverified against real
                // DVR starts, so they keep the wide label window.
                precision: crate::twitch::tracker::StartPrecision::MinuteLabel,
            });
        }
    }
    ordered
}

/// Fetch recent streams from a TwitchTracker channel streams page.
///
/// Only the first listing page is read. The site sits behind Cloudflare
/// bot protection, so without a browser session this typically fails with
/// 403; callers treat that as one unavailable source among several. A 404
/// (unknown channel) yields an empty list.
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
/// Recent streams at or after `since`, newest first.
///
/// # Errors
///
/// Returns an error when the request fails at the transport level or a
/// non-404 status arrives (including Cloudflare's 403 challenge).
pub async fn fetch_recent_streams_from(
    client: &Client,
    base_url: &str,
    username: &str,
    since: i64,
) -> Result<Vec<TrackerStream>> {
    let url = format!("{}/{username}/streams", base_url.trim_end_matches('/'));
    let body = with_retry(
        || async {
            let response = client.get(&url).send().await.map_err(classify_request)?;
            if response.status() == reqwest::StatusCode::NOT_FOUND {
                return Ok(String::new());
            }
            check_http_status(response.status())?;
            response.text().await.map_err(|error| {
                (
                    Failure::Permanent,
                    anyhow::anyhow!("Failed to read TwitchTracker page: {error}"),
                )
            })
        },
        3,
    )
    .await
    .with_context(|| format!("TwitchTracker request for '{username}' failed"))?;
    Ok(parse_channel_streams(&body, username, since))
}

/// Fetch recent streams from the public TwitchTracker site.
///
/// See [`fetch_recent_streams_from`] for the error contract.
///
/// # Arguments
///
/// * `client` - Shared HTTP client.
/// * `username` - Channel login name (already lowercased).
/// * `since` - Earliest start timestamp to keep.
///
/// # Returns
///
/// Recent streams at or after `since`, newest first.
///
/// # Errors
///
/// Returns an error when the request fails at the transport level or a
/// non-404 status arrives (including Cloudflare's 403 challenge).
pub async fn fetch_recent_streams(
    client: &Client,
    username: &str,
    since: i64,
) -> Result<Vec<TrackerStream>> {
    fetch_recent_streams_from(client, "https://twitchtracker.com", username, since).await
}

#[cfg(test)]
mod tests {
    use super::*;

    const LISTING: &str = concat!(
        r#"<a href="/spinahalina/streams/111">s</a><td>2026-01-03 00:00:00</td>"#,
        r#"<a href="/spinahalina/streams/222">s</a><td>2026-01-02T00:00:00</td>"#,
        r#"<a href="/spinahalina/streams/333">s</a><td>2025-12-31 00:00:00</td>"#,
    );

    #[test]
    fn streams_pair_ids_with_following_datetimes() {
        let streams = parse_channel_streams(LISTING, "spinahalina", 1767225600);
        assert_eq!(
            streams.iter().map(|stream| stream.id).collect::<Vec<_>>(),
            [111, 222]
        );
        assert_eq!(streams[0].base_timestamp, 1767398400);
        assert_eq!(streams[0].label, "2026-01-03 00:00:00");
    }

    #[test]
    fn datetimes_reject_impossible_dates() {
        let html = concat!(
            r#"<a href="/u/streams/11">s</a><span>2026-02-31 00:00:00</span>"#,
            r#"<a href="/u/streams/22">s</a><span>2026-01-02 00:00:00</span>"#,
        );
        let streams = parse_channel_streams(html, "u", 0);
        // The impossible date does not pair, and 22 still finds its own.
        assert_eq!(
            streams.iter().map(|stream| stream.id).collect::<Vec<_>>(),
            [22]
        );
    }

    /// Serve one canned reply from a background thread.
    fn serve_once(status: u16, body: &'static str) -> String {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let addr = listener.local_addr().expect("read local addr");
        std::thread::spawn(move || {
            // Permanent failures arrive once; transient ones may retry.
            for _ in 0..4 {
                let Ok((mut stream, _)) = listener.accept() else {
                    break;
                };
                let mut request = [0_u8; 1024];
                let _ = stream.read(&mut request);
                let reason = match status {
                    200 => "OK",
                    404 => "Not Found",
                    _ => "Forbidden",
                };
                let _ = write!(
                    stream,
                    "HTTP/1.1 {status} {reason}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
            }
        });
        format!("http://{addr}")
    }

    #[tokio::test]
    async fn fetch_reads_loopback_listing() {
        let base = serve_once(200, LISTING);
        let client = Client::new();
        let streams = fetch_recent_streams_from(&client, &base, "spinahalina", 1767225600)
            .await
            .expect("loopback listing works");
        assert_eq!(streams.len(), 2);
        assert_eq!(streams[0].id, 111);
    }

    #[tokio::test]
    async fn fetch_missing_channel_yields_empty() {
        let base = serve_once(404, "");
        let client = Client::new();
        let streams = fetch_recent_streams_from(&client, &base, "nosuchchannel", 0)
            .await
            .expect("404 is empty");
        assert!(streams.is_empty());
    }

    #[tokio::test]
    async fn fetch_bot_challenge_is_an_error() {
        let base = serve_once(403, "Just a moment...");
        let client = Client::new();
        let result = fetch_recent_streams_from(&client, &base, "u", 0).await;
        assert!(result.is_err(), "403 challenge surfaces as an error");
    }
}
